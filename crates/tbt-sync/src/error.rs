#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    #[error("Another synchronization is already running.")]
    Busy,
    #[error("This PC is not connected to a sync server.")]
    NotConnected,
    #[error("The synchronization was cancelled.")]
    Cancelled,
    #[error(
        "Enter an address that starts with http:// or https://, like https://sync.example.com."
    )]
    InvalidUrl,
    #[error("The device name must have 1 to 64 characters.")]
    InvalidDevice,
    #[error("The server did not answer ({0}). The data stays here until the next synchronization.")]
    Unreachable(String),
    #[error(
        "This PC does not know the server's certificate. Its SHA-256 fingerprint is {fingerprint}."
    )]
    UntrustedCertificate { fingerprint: String },
    #[error(
        "The server's certificate is no longer one that this PC trusts. Someone may be \
         intercepting the connection. Disconnect and connect again only if the certificate was \
         replaced on purpose."
    )]
    CertificateChanged,
    #[error("This address does not answer like a TokenBurnTrack sync server.")]
    UnexpectedAnswer,
    #[error("The server redirects to another address. Use this address instead: {0}")]
    Redirected(String),
    #[error("{}", wrong_protocol(*.0))]
    WrongProtocol(u32),
    #[error("The server no longer accepts this PC's login. Connect again.")]
    Unauthorized,
    #[error("Wrong username or password.")]
    BadCredentials,
    #[error("The server did not accept this login as a device. Disconnect, then connect again.")]
    DeviceRequired,
    #[error(
        "The server has no login yet. Open its web page, create the login with the setup code \
         from the server log and connect again."
    )]
    SetupRequired,
    #[error("The server has older data than this PC expects. Run a full sync.")]
    CursorAhead,
    #[error("The server was replaced again during the synchronization. Try again later.")]
    ServerReplaced,
    #[error("The server refused a request because it is too large.")]
    TooLarge,
    #[error("The server refused the data: {0}")]
    Invalid(String),
    #[error("The server refused the request ({status}): {message}")]
    BadRequest { status: u16, message: String },
    #[error("Too many failed attempts. Try again in {seconds} seconds.")]
    TooManyAttempts { seconds: u64 },
    #[error(
        "The server has a problem ({status}). The data stays here until the next synchronization."
    )]
    Server { status: u16 },
    #[error(
        "The server is behind a reverse proxy that does HTTPS. Set TBT_SYNC_TLS=off on the server."
    )]
    ProxyNeedsTlsOff,
    #[error("Cannot access {0}")]
    File(String),
    #[error("The local database could not be used: {0}")]
    Store(String),
}

fn wrong_protocol(server: u32) -> String {
    let side = if server > crate::client::PROTOCOL {
        "Update TokenBurnTrack on this PC."
    } else {
        "Update the sync server."
    };
    format!("The server uses another version of the sync protocol ({server}). {side}")
}

impl From<tbt_store::StoreError> for SyncError {
    fn from(e: tbt_store::StoreError) -> SyncError {
        SyncError::Store(e.to_string())
    }
}

impl From<tbt_pricing::PricingError> for SyncError {
    fn from(e: tbt_pricing::PricingError) -> SyncError {
        SyncError::Store(e.to_string())
    }
}
