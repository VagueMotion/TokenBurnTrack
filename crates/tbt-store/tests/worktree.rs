mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

fn at(key: &str, session: &str, ts: &str, project: &str) -> tbt_core::PricedEvent {
    let mut e = event(key, session, ts);
    e.project_path = Some(project.into());
    priced(e, 10, Some(1))
}

fn projects(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT path FROM project WHERE id != 0 ORDER BY path")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn session_usage(conn: &Connection) -> Vec<(String, i64, String, i64, i64)> {
    conn.prepare(
        "SELECT h.hour, h.session_id, p.path, h.events, h.cost_micros
         FROM hourly_session_usage h JOIN project p ON p.id = h.project_id
         ORDER BY 1, 2, 3",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn claude_worktree_counts_toward_main_project() {
    let mut db = Db::new();
    db.ingest(
        "/a.jsonl",
        &[
            at("k1", "s1", "2026-01-01T10:00:00Z", "/nonexistent/App"),
            at(
                "k2",
                "s2",
                "2026-01-01T10:10:00Z",
                "/nonexistent/App/.claude/worktrees/issue-1",
            ),
        ],
    );
    let raw = db.raw();
    assert_eq!(projects(&raw), ["/nonexistent/App"]);
    let rows = hourly(&raw);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].events, 2);
}

fn tempdir() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = if cfg!(unix) {
        fs::canonicalize(tmp.path()).unwrap()
    } else {
        tmp.path().to_path_buf()
    };
    (tmp, root)
}

fn make_repo(path: &str) {
    let git = Path::new(path).join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

fn list_deleted_worktree(main: &str, wt: &str) {
    let admin = Path::new(main).join(".git/worktrees/w1");
    fs::create_dir_all(&admin).unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    let dotgit = Path::new(wt).join(".git");
    fs::write(admin.join("gitdir"), format!("{}\n", dotgit.display())).unwrap();
}

fn store(db: &mut Db, paths: &[&str]) {
    for path in paths {
        db.ingest(
            &format!("{path}.jsonl"),
            &[at(path, path, "2026-01-01T10:00:00Z", path)],
        );
    }
}

fn assert_fold_is_idle(db: &mut Db) {
    let raw = db.raw();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
}

/// A main checkout at `<tmp>/repo` with git metadata for a linked worktree at
/// `<tmp>/wt/w1`; the worktree directory itself is created only when `live`.
fn repo_with_worktree(live: bool) -> (tempfile::TempDir, String, String) {
    let (tmp, root) = tempdir();
    let main = root.join("repo");
    let admin = main.join(".git/worktrees/w1");
    fs::create_dir_all(&admin).unwrap();
    fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    let wt = root.join("wt/w1");
    fs::write(
        admin.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    if live {
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_owned();
    (tmp, s(&main), s(&wt))
}

#[test]
fn stored_worktree_projects_are_folded_into_main_project() {
    let (_tmp, main, wt) = repo_with_worktree(false);
    let mut db = Db::new();
    // The worktree is seen before its main project exists, so it is stored on its own.
    db.ingest(
        "/a.jsonl",
        &[
            at("k1", "s1", "2026-01-01T10:00:00Z", &wt),
            at("k2", "s1", "2026-01-01T11:00:00Z", &wt),
        ],
    );
    db.ingest(
        "/b.jsonl",
        &[
            at("k3", "s2", "2026-01-01T10:30:00Z", &main),
            at("k4", "s1", "2026-01-01T10:40:00Z", &main),
        ],
    );
    let raw = db.raw();
    assert_eq!(projects(&raw).len(), 2);

    // Git still lists the deleted worktree under the main checkout.
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 1);
    assert_eq!(projects(&raw), std::slice::from_ref(&main));
    assert_eq!(hourly(&raw), hourly_from_events(&raw));
    let rows = hourly(&raw);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].events, 3);
    assert_eq!(rows[0].cost, 30);
    assert!(rows.iter().all(|r| r.project == main));
    let usage = session_usage(&raw);
    assert_eq!(usage.len(), 3);
    assert!(usage.iter().all(|u| u.2 == main));
    let s1_10h = usage
        .iter()
        .find(|u| u.0.starts_with("2026-01-01T10") && u.3 == 2);
    assert!(s1_10h.is_some(), "{usage:?}");
    let session_projects: i64 = raw
        .query_row(
            "SELECT COUNT(DISTINCT project_id) FROM session WHERE project_id != 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(session_projects, 1);

    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
}

#[test]
fn same_named_project_without_evidence_is_not_merged() {
    let mut db = Db::new();
    db.ingest(
        "/a.jsonl",
        &[
            at("k1", "s1", "2026-01-01T10:00:00Z", "/nonexistent/p/App"),
            at(
                "k2",
                "s2",
                "2026-01-01T10:10:00Z",
                "/nonexistent/.herdr/worktrees/App/w1",
            ),
            at(
                "k3",
                "s3",
                "2026-01-01T10:20:00Z",
                "/nonexistent/worktrees/App/tmp",
            ),
        ],
    );
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
    assert_eq!(projects(&db.raw()).len(), 3);
}

#[test]
fn worktree_seen_live_still_resolves_after_deletion() {
    let (_tmp, main, wt) = repo_with_worktree(true);
    let mut db = Db::new();
    db.ingest("/a.jsonl", &[at("k1", "s1", "2026-01-01T10:00:00Z", &wt)]);
    let raw = db.raw();
    assert_eq!(projects(&raw), std::slice::from_ref(&main));

    // `git worktree remove` deletes both the worktree and git's record of it.
    fs::remove_dir_all(&wt).unwrap();
    fs::remove_dir_all(Path::new(&main).join(".git/worktrees")).unwrap();
    db.ingest("/b.jsonl", &[at("k2", "s2", "2026-01-01T11:00:00Z", &wt)]);
    assert_eq!(projects(&raw), [main]);
}

#[test]
fn stored_subdirectories_are_folded_and_rollups_match_events() {
    let (_tmp, root) = tempdir();
    let main = root.join("repo").to_str().unwrap().to_owned();
    let (x, y) = (format!("{main}/crates/x"), format!("{main}/crates/y"));
    let mut db = Db::new();
    db.ingest(
        "/a.jsonl",
        &[
            at("k1", "s1", "2026-01-01T10:00:00Z", &main),
            at("k2", "s1", "2026-01-01T10:10:00Z", &x),
            at("k3", "s1", "2026-01-01T10:20:00Z", &y),
            at("k4", "s2", "2026-01-01T11:00:00Z", &y),
        ],
    );
    let raw = db.raw();
    assert_eq!(projects(&raw).len(), 3);

    make_repo(&main);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 2);
    assert_eq!(projects(&raw), std::slice::from_ref(&main));
    assert_eq!(hourly(&raw), hourly_from_events(&raw));
    let usage: Vec<_> = session_usage(&raw)
        .into_iter()
        .map(|(_, _, project, events, cost)| (project, events, cost))
        .collect();
    assert_eq!(usage, [(main.clone(), 3, 30), (main, 1, 10)]);
    assert_fold_is_idle(&mut db);
}

#[test]
fn fold_converges_when_only_a_subdirectory_and_a_listed_worktree_are_stored() {
    let (_tmp, root) = tempdir();
    let main = root.join("repo").to_str().unwrap().to_owned();
    let wt = root.join("a/w1").to_str().unwrap().to_owned();
    let mut db = Db::new();
    store(&mut db, &[&wt, &format!("{main}/crates/x")]);
    make_repo(&main);
    list_deleted_worktree(&main, &wt);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 2);
    assert_eq!(projects(&db.raw()), std::slice::from_ref(&main));
    assert_fold_is_idle(&mut db);

    fs::remove_dir_all(Path::new(&main).join(".git/worktrees")).unwrap();
    store(&mut db, &[&format!("{wt}/src")]);
    assert_eq!(projects(&db.raw()), [main]);
}

#[test]
fn fold_converges_for_a_claude_worktree_in_a_deleted_tool_worktree() {
    for outer_stored in [false, true] {
        let (_tmp, root) = tempdir();
        let main = root.join("p/App").to_str().unwrap().to_owned();
        let outer = root.join(".herdr/worktrees/App/w1");
        let outer = outer.to_str().unwrap();
        let mut db = Db::new();
        store(&mut db, &[&format!("{main}/src")]);
        let inner = format!("{outer}/.claude/worktrees/w2");
        db.raw()
            .execute(
                "INSERT INTO project(path, name) VALUES (?1, 'w2')",
                [&inner],
            )
            .unwrap();
        store(&mut db, &[&inner]);
        if outer_stored {
            store(&mut db, &[outer]);
        }
        make_repo(&main);
        let folded = if outer_stored { 3 } else { 2 };
        assert_eq!(db.store.fold_projects_into_repos().unwrap(), folded);
        assert_eq!(projects(&db.raw()), [main]);
        assert_fold_is_idle(&mut db);
    }
}

#[cfg(unix)]
#[test]
fn fold_converges_for_subdirectories_under_two_spellings() {
    for link_first in [false, true] {
        let (_tmp, root) = tempdir();
        let real = root.join("real").to_str().unwrap().to_owned();
        let link = root.join("link").to_str().unwrap().to_owned();
        let x = format!("{link}/repo/crates/x");
        let y = format!("{real}/repo/crates/y");
        let mut db = Db::new();
        if link_first {
            store(&mut db, &[&x, &y]);
        } else {
            store(&mut db, &[&y, &x]);
        }
        make_repo(&format!("{real}/repo"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(db.store.fold_projects_into_repos().unwrap(), 2);
        assert_eq!(projects(&db.raw()), [format!("{real}/repo")]);
        assert_fold_is_idle(&mut db);
    }
}

#[cfg(unix)]
#[test]
fn two_spellings_fold_once_and_stay_together_after_the_repo_is_hidden() {
    let (_tmp, root) = tempdir();
    let real = root.join("repo").to_str().unwrap().to_owned();
    let link = root.join("link").to_str().unwrap().to_owned();
    let mut db = Db::new();
    store(&mut db, &[&link, &real]);
    make_repo(&real);
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 1);
    assert_eq!(projects(&db.raw()), std::slice::from_ref(&real));
    assert_fold_is_idle(&mut db);

    fs::remove_file(&link).unwrap();
    fs::remove_dir_all(&real).unwrap();
    store(&mut db, &[&link, &format!("{link}/src")]);
    assert_eq!(projects(&db.raw()), [real]);
    assert_fold_is_idle(&mut db);
}

#[test]
fn name_matching_is_skipped_on_ingest_and_kept_once_recorded() {
    let (_tmp, root) = tempdir();
    let path = |rel: &str| root.join(rel).to_str().unwrap().to_owned();
    let main = path("p/App");
    let wt = path(".herdr/worktrees/App/w1");
    make_repo(&main);
    let mut db = Db::new();
    store(&mut db, &[&main, &wt]);
    assert_eq!(projects(&db.raw()), [wt.clone(), main.clone()]);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 1);
    assert_eq!(projects(&db.raw()), std::slice::from_ref(&main));

    let second = path("q/App");
    make_repo(&second);
    store(&mut db, &[&second, &format!("{wt}/src")]);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
    assert_eq!(projects(&db.raw()), [main, second]);
}

#[test]
fn name_matching_ignores_same_named_folders_inside_a_repo() {
    let (_tmp, root) = tempdir();
    let path = |rel: &str| root.join(rel).to_str().unwrap().to_owned();
    let main = path("p/App");
    let mut db = Db::new();
    store(
        &mut db,
        &[
            &path("p/App/app/x/App"),
            &path(".t3/worktrees/App/w1"),
            &path("worktrees/App/w2"),
        ],
    );
    make_repo(&main);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 2);
    assert_eq!(projects(&db.raw()), [main, path("worktrees/App/w2")]);
    assert_fold_is_idle(&mut db);
}

#[test]
fn hidden_second_repo_of_the_same_name_blocks_name_matching() {
    let (_tmp, root) = tempdir();
    let path = |rel: &str| root.join(rel).to_str().unwrap().to_owned();
    make_repo(&path("p/App"));
    let mut db = Db::new();
    store(
        &mut db,
        &[
            &path("p/App"),
            &path("hidden/App"),
            &path(".herdr/worktrees/App/w1"),
        ],
    );
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
    assert_eq!(projects(&db.raw()).len(), 3);
}

#[test]
fn deleted_worktree_folds_into_its_own_repo_inside_another_repo() {
    let (_tmp, root) = tempdir();
    let ws = root.join("ws").to_str().unwrap().to_owned();
    let nested = format!("{ws}/B");
    let wt = format!("{ws}/wt/B-f");
    let mut db = Db::new();
    store(&mut db, &[&ws, &format!("{nested}/src"), &wt]);
    make_repo(&ws);
    make_repo(&nested);
    list_deleted_worktree(&nested, &wt);
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 2);
    let events: Vec<(String, i64)> = db
        .raw()
        .prepare(
            "SELECT p.path, COUNT(*) FROM usage_event e JOIN project p ON p.id = e.project_id
             GROUP BY 1 ORDER BY 1",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(events, [(ws, 1), (nested, 2)]);
    assert_fold_is_idle(&mut db);
}
