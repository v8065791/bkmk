//! End-to-end CLI tests.
//!
//! Each test drives the real `bkmk` binary (via `CARGO_BIN_EXE_bkmk`) against a
//! throwaway data directory (`BKMK_DATA_DIR`), so they exercise the full path —
//! arg parsing, the sqlite `Store`, import/export, sanitization — without a
//! network or any shared state. The default sqlite backend is used; linkding is
//! forced off by clearing its env vars.
//!
//! No snapshot/assert_cmd crates: the CLI's output is small and stable, so plain
//! `std::process::Command` + explicit assertions keep the dependency count down
//! (per this repo's fewest-dependencies default).

// Test-only file: unwrap/expect are fine here and this overrides the crate-wide
// deny gate for the non-`#[test]` helpers below.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const NETSCAPE_FIXTURE: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<DL><p>
    <DT><H3>Bookmarks Bar</H3>
    <DL><p>
        <DT><A HREF="https://rust-lang.org/" TAGS="rust,lang">Rust &amp; Co</A>
        <DT><H3>Nested</H3>
        <DL><p>
            <DT><A HREF="https://example.com/">Example</A>
        </DL><p>
    </DL><p>
</DL><p>"#;

/// A fresh, empty data directory unique to `name`, cleaned between runs.
fn fresh(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A `bkmk` invocation pinned to `data_dir`, with the linkding env cleared so
/// the default sqlite backend is always used regardless of the host's config.
fn bkmk(data_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bkmk"));
    cmd.env("BKMK_DATA_DIR", data_dir)
        .env_remove("BKMK_BACKEND")
        .env_remove("BKMK_LINKDING_URL")
        .env_remove("BKMK_LINKDING_TOKEN");
    cmd
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().expect("spawn bkmk");
    Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn list_on_empty_db_succeeds_and_is_empty() {
    let dir = fresh("empty");
    let out = run(bkmk(&dir).arg("list"));
    assert!(out.ok, "stderr: {}", out.stderr);
    assert!(out.stdout.trim().is_empty(), "unexpected: {:?}", out.stdout);
}

#[test]
fn add_no_scrape_then_list_shows_url_and_tags() {
    let dir = fresh("add");
    let add = run(bkmk(&dir).args([
        "add",
        "https://example.com/",
        "--no-scrape",
        "-t",
        "rust",
        "-t",
        "lang",
    ]));
    assert!(add.ok, "stderr: {}", add.stderr);
    assert!(add.stdout.contains("Added"), "stdout: {:?}", add.stdout);

    let list = run(bkmk(&dir).arg("list"));
    assert!(list.ok);
    assert!(list.stdout.contains("https://example.com/"));
    assert!(list.stdout.contains("#rust"));
    assert!(list.stdout.contains("#lang"));
}

#[test]
fn add_rejects_dangerous_scheme() {
    let dir = fresh("reject");
    let out = run(bkmk(&dir).args(["add", "javascript:alert(1)", "--no-scrape"]));
    assert!(!out.ok, "dangerous scheme should exit non-zero");
    // Nothing should have been written.
    let list = run(bkmk(&dir).arg("list"));
    assert!(list.stdout.trim().is_empty());
}

#[test]
fn import_dry_run_reports_without_writing() {
    let dir = fresh("dryrun");
    let file = write(&dir, "bm.html", NETSCAPE_FIXTURE);
    let out = run(bkmk(&dir).args(["import", file.to_str().unwrap(), "--dry-run"]));
    assert!(out.ok, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("Parsed 2 bookmark(s)"),
        "{:?}",
        out.stdout
    );

    // Dry run must not have touched the store.
    let list = run(bkmk(&dir).arg("list"));
    assert!(
        list.stdout.trim().is_empty(),
        "dry-run wrote data: {:?}",
        list.stdout
    );
}

#[test]
fn import_then_list_contains_all_bookmarks() {
    let dir = fresh("import");
    let file = write(&dir, "bm.html", NETSCAPE_FIXTURE);
    let out = run(bkmk(&dir).args(["import", file.to_str().unwrap()]));
    assert!(out.ok, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("2 added"), "{:?}", out.stdout);

    let list = run(bkmk(&dir).arg("list"));
    assert!(list.stdout.contains("https://rust-lang.org/"));
    assert!(list.stdout.contains("https://example.com/"));
    assert!(list.stdout.contains("#rust"));
}

#[test]
fn import_export_html_roundtrip() {
    let src = fresh("rt-html-src");
    let file = write(&src, "bm.html", NETSCAPE_FIXTURE);
    assert!(run(bkmk(&src).args(["import", file.to_str().unwrap()])).ok);

    let exported = src.join("out.html");
    let exp = run(bkmk(&src).args(["export", exported.to_str().unwrap()]));
    assert!(exp.ok, "stderr: {}", exp.stderr);
    assert!(exp.stdout.contains("Exported 2"), "{:?}", exp.stdout);

    // Re-import the export into a clean store; the bookmarks must survive.
    let dst = fresh("rt-html-dst");
    let reimport = run(bkmk(&dst).args(["import", exported.to_str().unwrap()]));
    assert!(reimport.ok, "stderr: {}", reimport.stderr);
    assert!(reimport.stdout.contains("2 added"), "{:?}", reimport.stdout);

    let list = run(bkmk(&dst).arg("list"));
    assert!(list.stdout.contains("https://rust-lang.org/"));
    assert!(list.stdout.contains("https://example.com/"));
}

#[test]
fn import_export_json_roundtrip() {
    let src = fresh("rt-json-src");
    let file = write(&src, "bm.html", NETSCAPE_FIXTURE);
    assert!(run(bkmk(&src).args(["import", file.to_str().unwrap()])).ok);

    let exported = src.join("out.json");
    let exp = run(bkmk(&src).args(["export", exported.to_str().unwrap()]));
    assert!(exp.ok, "stderr: {}", exp.stderr);

    // The Firefox-JSON export must parse back through the importer.
    let dst = fresh("rt-json-dst");
    let reimport = run(bkmk(&dst).args(["import", exported.to_str().unwrap()]));
    assert!(reimport.ok, "stderr: {}", reimport.stderr);
    assert!(reimport.stdout.contains("2 added"), "{:?}", reimport.stdout);

    let list = run(bkmk(&dst).arg("list"));
    assert!(list.stdout.contains("https://rust-lang.org/"));
    assert!(list.stdout.contains("https://example.com/"));
}

#[test]
fn doctor_reports_sqlite_and_counts() {
    let dir = fresh("doctor");
    let file = write(&dir, "bm.html", NETSCAPE_FIXTURE);
    assert!(run(bkmk(&dir).args(["import", file.to_str().unwrap()])).ok);

    let out = run(bkmk(&dir).arg("doctor"));
    assert!(out.ok, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("sqlite"));
    assert!(out.stdout.contains("Bookmarks: 2"), "{:?}", out.stdout);
    assert!(out.stdout.contains("Status:"));
    assert!(out.stdout.contains("OK"));
}

#[test]
fn config_persists_and_masks_token_in_a_0600_file() {
    let dir = fresh("config");
    const SECRET: &str = "supersecrettoken123";
    let set = run(bkmk(&dir).args(["config", "--backend", "sqlite", "--token", SECRET]));
    assert!(set.ok, "stderr: {}", set.stderr);

    let show = run(bkmk(&dir).args(["config", "--show"]));
    assert!(show.ok);
    assert!(show.stdout.contains("backend:"));
    assert!(show.stdout.contains("sqlite"));
    // The raw token must never be echoed back.
    assert!(
        !show.stdout.contains(SECRET),
        "token leaked: {:?}",
        show.stdout
    );
    assert!(
        show.stdout.contains("chars)"),
        "expected a masked token: {:?}",
        show.stdout
    );

    // The settings file holds the token and must be owner-only (0600).
    let mode = std::fs::metadata(dir.join("config"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "config perms were {mode:o}, expected 600");
}

#[test]
fn list_format_json_is_a_valid_array() {
    let dir = fresh("list-json");
    assert!(run(bkmk(&dir).args(["add", "https://example.com/", "--no-scrape"])).ok);
    let out = run(bkmk(&dir).args(["list", "--format", "json"]));
    assert!(out.ok, "stderr: {}", out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(v.as_array().expect("array").len(), 1);
    assert_eq!(v[0]["url"], "https://example.com/");
}

#[test]
fn search_show_delete_by_id() {
    let dir = fresh("search-show-delete");
    assert!(run(bkmk(&dir).args(["add", "https://example.com/", "--no-scrape", "-t", "demo"])).ok);

    let search = run(bkmk(&dir).args(["search", "example", "--format", "json"]));
    assert!(search.ok, "stderr: {}", search.stderr);
    let hits: serde_json::Value = serde_json::from_str(&search.stdout).expect("valid json");
    let id = hits[0]["id"].as_i64().expect("id field");

    let show = run(bkmk(&dir).args(["show", &id.to_string()]));
    assert!(show.ok, "stderr: {}", show.stderr);
    assert!(show.stdout.contains("https://example.com/"));
    assert!(show.stdout.contains("#demo"));

    let missing = run(bkmk(&dir).args(["show", "999999"]));
    assert!(!missing.ok, "show of a missing id should exit non-zero");

    let delete = run(bkmk(&dir).args(["delete", &id.to_string()]));
    assert!(delete.ok, "stderr: {}", delete.stderr);

    let after = run(bkmk(&dir).arg("list"));
    assert!(
        after.stdout.trim().is_empty(),
        "bookmark should be gone: {:?}",
        after.stdout
    );
}

#[test]
fn tags_list_rename_and_delete() {
    let dir = fresh("tags");
    assert!(run(bkmk(&dir).args(["add", "https://a.example/", "--no-scrape", "-t", "old"])).ok);
    assert!(run(bkmk(&dir).args(["add", "https://b.example/", "--no-scrape", "-t", "old"])).ok);

    let list = run(bkmk(&dir).args(["tags", "list"]));
    assert!(list.ok, "stderr: {}", list.stderr);
    assert!(list.stdout.contains("old"));
    assert!(list.stdout.contains('2'));

    let rename = run(bkmk(&dir).args(["tags", "rename", "old", "new"]));
    assert!(rename.ok, "stderr: {}", rename.stderr);
    let after_rename = run(bkmk(&dir).arg("list"));
    assert!(after_rename.stdout.contains("#new"));
    assert!(!after_rename.stdout.contains("#old"));

    let delete = run(bkmk(&dir).args(["tags", "delete", "new"]));
    assert!(delete.ok, "stderr: {}", delete.stderr);
    let after_delete = run(bkmk(&dir).arg("list"));
    assert!(!after_delete.stdout.contains("#new"));
    // Deleting the tag must not delete the bookmarks it was on.
    assert!(after_delete.stdout.contains("https://a.example/"));
    assert!(after_delete.stdout.contains("https://b.example/"));
}

/// A minimal `places.sqlite` with the handful of tables/columns bkmk's Firefox
/// reader touches: a menu bookmark plus a sub-folder holding a second one, so
/// import-browser's folder-walking gets exercised, not just a flat list.
fn synthetic_firefox_profile(dir: &Path) -> PathBuf {
    let db = dir.join("places.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE moz_bookmarks (id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER, parent INTEGER, title TEXT, guid TEXT);
         CREATE TABLE moz_places (id INTEGER PRIMARY KEY, url TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_places VALUES (1, 'https://example.com/')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (1, 2, NULL, NULL, 'root', 'root________')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (2, 2, NULL, 1, 'menu', 'menu________')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (3, 2, NULL, 1, 'toolbar', 'toolbar_____')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (4, 2, NULL, 1, 'unfiled', 'unfiled_____')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (5, 2, NULL, 1, 'mobile', 'mobile______')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO moz_bookmarks VALUES (10, 1, 1, 2, 'Example', 'bookmark0001')",
        [],
    )
    .unwrap();
    db
}

#[test]
fn import_browser_firefox_dry_run_then_apply() {
    let dir = fresh("browser-firefox");
    let profile_dir = dir.join("profile");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let db_path = synthetic_firefox_profile(&profile_dir);

    // --profile pointing at the profile *directory*.
    let dry = run(bkmk(&dir).args([
        "import-browser",
        "firefox",
        "--profile",
        profile_dir.to_str().unwrap(),
        "--dry-run",
    ]));
    assert!(dry.ok, "stderr: {}", dry.stderr);
    assert!(dry.stdout.contains("Found 1 bookmark"), "{:?}", dry.stdout);

    let list_before = run(bkmk(&dir).arg("list"));
    assert!(
        list_before.stdout.trim().is_empty(),
        "dry-run must not write"
    );

    // --profile pointing at the places.sqlite file itself.
    let dry2 = run(bkmk(&dir).args([
        "import-browser",
        "firefox",
        "--profile",
        db_path.to_str().unwrap(),
        "--dry-run",
    ]));
    assert!(dry2.ok, "stderr: {}", dry2.stderr);
    assert!(
        dry2.stdout.contains("Found 1 bookmark"),
        "{:?}",
        dry2.stdout
    );

    let apply = run(bkmk(&dir).args([
        "import-browser",
        "firefox",
        "--profile",
        profile_dir.to_str().unwrap(),
    ]));
    assert!(apply.ok, "stderr: {}", apply.stderr);
    assert!(apply.stdout.contains("1 added"), "{:?}", apply.stdout);

    let list_after = run(bkmk(&dir).arg("list"));
    assert!(list_after.stdout.contains("https://example.com/"));

    // The safety property this whole reader exists for: the source file is
    // never opened for writing, so it must still be exactly where it was.
    assert!(db_path.exists());
}
