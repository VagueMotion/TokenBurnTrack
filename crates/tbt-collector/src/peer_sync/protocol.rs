//! The line protocol two PCs speak over one connection.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};

use anyhow::{Context, bail, ensure};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use tbt_store::DayBundle;

use super::{Local, Manifest, check_bundle, check_peer, clean, fail_if_any};

pub(super) const PROTOCOL: u32 = 1;

/// Far above the busiest day, and still a bound on what a peer can make us hold.
pub(super) const MAX_LINE: u64 = 256 * 1024 * 1024;
const MAX_BANNER: usize = 1024 * 1024;

/// One JSON object per line.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Message {
    Hello {
        protocol: u32,
        machine_id: String,
        name: String,
    },
    Manifest {
        days: Manifest,
    },
    Want {
        days: BTreeSet<Date>,
    },
    Bundle(Box<DayBundle>),
    End {},
    Done {
        events: u64,
    },
    Error {
        message: String,
    },
}

/// The other side stopped and said why.
#[derive(Debug, thiserror::Error)]
#[error("the other PC reported: {0}")]
struct PeerError(String);

pub(super) struct Connection<R, W: Write> {
    reader: BufReader<R>,
    writer: BufWriter<W>,
}

impl<R: Read, W: Write> Connection<R, W> {
    pub(super) fn new(reader: R, writer: W) -> Connection<R, W> {
        Connection {
            reader: BufReader::new(reader),
            writer: BufWriter::with_capacity(64 * 1024, writer),
        }
    }

    pub(super) fn send(&mut self, message: &Message) -> io::Result<()> {
        serde_json::to_writer(&mut self.writer, message)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    fn recv(&mut self) -> anyhow::Result<Message> {
        let line = read_line(&mut self.reader, MAX_LINE)?;
        let message = serde_json::from_slice(&line).context("unreadable message")?;
        accept(message)
    }

    /// Skips what a login shell prints before the server starts.
    fn recv_after_banner(&mut self) -> anyhow::Result<Message> {
        let mut skipped = 0;
        loop {
            let line = read_line(&mut self.reader, MAX_BANNER as u64)?;
            match serde_json::from_slice(&line) {
                Ok(message @ (Message::Hello { .. } | Message::Error { .. })) => {
                    return accept(message);
                }
                _ => skipped += line.len(),
            }
            ensure!(skipped <= MAX_BANNER, "no TokenBurnTrack on the other side");
        }
    }

    /// A broken connection is only the symptom if the peer gave a reason before it left.
    fn reason_for(&mut self, broken: anyhow::Error) -> anyhow::Error {
        if !broken.is::<io::Error>() {
            return broken;
        }
        match self.recv() {
            Err(e) if e.is::<PeerError>() => e,
            _ => broken,
        }
    }
}

fn accept(message: Message) -> anyhow::Result<Message> {
    match message {
        Message::Error { message } => Err(PeerError(clean(&message)).into()),
        message => Ok(message),
    }
}

fn read_line(reader: &mut impl BufRead, max: u64) -> anyhow::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(max).read_until(b'\n', &mut line)?;
    if line.last() == Some(&b'\n') {
        return Ok(line);
    }
    ensure!(
        (line.len() as u64) < max,
        "a line is longer than {max} bytes"
    );
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the connection closed early").into())
}

fn unexpected<T>(expected: &str) -> anyhow::Result<T> {
    bail!("the other PC did not send {expected}")
}

/// The side that opened the connection.
pub(super) fn run_client<R: Read, W: Write>(
    local: &Local<'_>,
    conn: &mut Connection<R, W>,
) -> anyhow::Result<()> {
    let result = client(local, conn).map_err(|e| conn.reason_for(e));
    if let Err(e) = &result {
        report(conn, e);
    }
    result
}

/// The side that was called. Returns the number of new events.
pub(super) fn run_server<'a, R: Read, W: Write>(
    local: impl FnOnce() -> anyhow::Result<Local<'a>>,
    reader: R,
    writer: W,
) -> anyhow::Result<u64> {
    let mut conn = Connection::new(reader, writer);
    // Ends what a login shell may have printed without a line break.
    conn.writer.write_all(b"\n")?;
    let result = local().and_then(|local| server(&local, &mut conn));
    if let Err(e) = &result {
        report(&mut conn, e);
    }
    result
}

fn report<R: Read, W: Write>(conn: &mut Connection<R, W>, e: &anyhow::Error) {
    if !e.is::<PeerError>() && !e.is::<io::Error>() {
        let _ = conn.send(&Message::Error {
            message: format!("{e:#}"),
        });
    }
}

fn client<R: Read, W: Write>(local: &Local<'_>, conn: &mut Connection<R, W>) -> anyhow::Result<()> {
    conn.send(&hello(local))?;
    let hello = conn.recv_after_banner()?;
    let peer = peer_of(local, hello)?;
    let Message::Manifest { days } = conn.recv()? else {
        return unexpected("its days");
    };
    let wanted = local.missing_days(&peer, &days)?;
    conn.send(&Message::Want {
        days: wanted.clone(),
    })?;
    conn.send(&Message::Manifest {
        days: local.manifest()?.clone(),
    })?;
    let failed = receive_days(local, conn, &peer, wanted)?;

    let Message::Want { days } = conn.recv()? else {
        return unexpected("the days it needs");
    };
    send_days(local, conn, &days)?;
    let Message::Done { events } = conn.recv()? else {
        return unexpected("a confirmation");
    };
    tracing::debug!(peer = peer, events, "the peer imported our days");
    fail_if_any(failed)
}

fn server<R: Read, W: Write>(
    local: &Local<'_>,
    conn: &mut Connection<R, W>,
) -> anyhow::Result<u64> {
    let theirs = conn.recv()?;
    // Sent before the check, so an incompatible client can name the PC to update.
    conn.send(&hello(local))?;
    let peer = peer_of(local, theirs)?;
    conn.send(&Message::Manifest {
        days: local.manifest()?.clone(),
    })?;
    // Both are read before the first bundle goes out, or full pipes could block both sides.
    let Message::Want { days: requested } = conn.recv()? else {
        return unexpected("the days it needs");
    };
    let Message::Manifest { days } = conn.recv()? else {
        return unexpected("its days");
    };
    send_days(local, conn, &requested)?;

    let wanted = local.missing_days(&peer, &days)?;
    conn.send(&Message::Want {
        days: wanted.clone(),
    })?;
    fail_if_any(receive_days(local, conn, &peer, wanted)?)?;
    let events = local.events_new();
    conn.send(&Message::Done { events })?;
    Ok(events)
}

fn hello(local: &Local<'_>) -> Message {
    Message::Hello {
        protocol: PROTOCOL,
        machine_id: local.machine_id.clone(),
        name: local.name.clone(),
    }
}

/// The checked machine id of the peer.
fn peer_of(local: &Local<'_>, message: Message) -> anyhow::Result<String> {
    let Message::Hello {
        protocol,
        machine_id,
        name,
    } = message
    else {
        return unexpected("a greeting");
    };
    check_peer(local, protocol, &machine_id, &name)?;
    Ok(machine_id)
}

fn send_days<R: Read, W: Write>(
    local: &Local<'_>,
    conn: &mut Connection<R, W>,
    days: &BTreeSet<Date>,
) -> anyhow::Result<()> {
    let store = local.store()?;
    for day in local.manifest()?.keys().filter(|d| days.contains(d)) {
        let bundle = local.export(&store, *day)?;
        conn.send(&Message::Bundle(Box::new(bundle)))?;
    }
    conn.send(&Message::End {})?;
    Ok(())
}

/// Imports days as they arrive. Returns those that could not be imported, which do not
/// stop the others.
fn receive_days<R: Read, W: Write>(
    local: &Local<'_>,
    conn: &mut Connection<R, W>,
    peer: &str,
    mut wanted: BTreeSet<Date>,
) -> anyhow::Result<Vec<String>> {
    let mut failed = Vec::new();
    loop {
        match conn.recv()? {
            Message::Bundle(bundle) => {
                check_bundle(&bundle, peer)?;
                let day = bundle.day;
                ensure!(wanted.remove(&day), "the other PC sent {day} unasked");
                if let Err(e) = local.import(*bundle)? {
                    failed.push(format!("{day}: {e}"));
                }
            }
            Message::End {} => return Ok(failed),
            _ => return unexpected("a day"),
        }
    }
}
