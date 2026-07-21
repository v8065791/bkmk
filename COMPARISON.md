# bkmk vs cabinet-tui — comparison & improvement plan

_Assessment date: 2026-07-20. Covers `bkmk/` (this repo), `cabinet-tui/` (a fork
of upstream `bmm`), and the 16-project survey in `references/`._

---

## 1. What each project actually is

These are **not peer projects**, and that framing colours everything below.

| | **bkmk** | **cabinet-tui** |
|---|---|---|
| Origin | Written from scratch | Fork of `bmm` v0.3.1 (Dhruv Thakur) |
| Version | 0.1.0 | 0.3.1 (inherited) |
| Source LOC | ~5,034 | ~9,620 |
| Local additions | (all of it) | ~1,100 LOC grafted on (`folders.rs`, `linkding.rs`, `scrape.rs`, `store.rs`, `handle.rs`) |
| Under git locally | **No** | No (but has a live upstream w/ history) |
| Upstream tooling | None | 7 GitHub workflows, cargo-dist, `deny.toml`, `clippy.toml`, benchmarks, CHANGELOG |
| Edition | 2021 | 2024 |
| Async runtime | **None** (threads) | tokio multi-thread |

`bkmk` reads as a later, cleaner re-implementation of the same idea:
`sanitize.rs` is near-identical in both (same functions, same tests, one-line
offset), which suggests shared lineage.

---

## 2. The reference landscape (`references/`, 16 projects)

Surveyed for ideas worth porting into bkmk. Grouped by relevance:

**Direct peers (Rust, bookmark TUI/CLI):**
- **bm** (215 LOC) — minimal `cd`-bookmark picker; shell-integration pattern (`bm` prints a path, shell `cd`s to it). Trivial but the *shell-function integration* idea is worth stealing.
- **bmm** (upstream of cabinet-tui) — clean Elm architecture, strong CLI surface, snapshot tests, benchmarks vs buku.
- **bookmark** (Rust, ~4.7k LOC) — released/versioned URL bookmark manager.
- **rbmenu-tui** (895 LOC) — TUI front-end over a separate `rbmenu` daemon; client/daemon split.

**Feature-reference (mature, other languages):**
- **buku** (Python, 13.7k LOC) — the gold standard for *features*: auto-import from 6 browsers, Wayback Machine cached-page browsing, editor integration, regex + substring search with on-the-fly mode switch, import/export to HTML/XBEL/Markdown/RSS/Org, encryption, shell completion + man page, multi-threaded full-DB refresh, tag redirection operators (`>>`, `>`, `<<`).
- **gosuki** (Go, 34k LOC) — real-time, extension-free multi-browser bookmark *tracker*; single binary, portable DB, multi-device sync + archiving. The "watch the browser's own bookmark DB" model.
- **tuibookie** (Go) — Gist sync, git-repo shared bookmarks, parameterized commands with `{{variables}}`, confirm-before-execute.
- **omnivore** (90k LOC) — full read-later service; out of scope but a source of read-later UX ideas.
- **nb**, **RBMenu**, **Linkora**, **webopen**, **intelli-shell** — adjacent CLI/TUI note & command managers.

**Infra references:** `ratatui`, `bubbletea`, `ratatui-bubbletea` (UI library sources, not bookmark tools).

**Takeaway:** bkmk already matches or beats every Rust peer on architecture. The
*feature* gaps that matter are all defined by **buku** (browser auto-import,
cached-page/archive, richer search, more export formats) and the **sync** ideas
from gosuki/tuibookie.

---

## 3. Dimension-by-dimension

### 3.1 Correctness & stability — **bkmk wins**

The single most important correction to an earlier snap judgement:

- **bkmk has 2 `unwrap`/`expect` in production code**, not 104. The 100+ hits are
  all inside `#[cfg(test)]` modules. The two real ones are provably safe:
  - `scrape.rs:190` — `Selector::parse(...).expect("static selector")` on a
    string literal.
  - `linkding.rs:688` — `new_path.last_mut().unwrap()` guarded by an
    empty-name `bail!` immediately above.
  - `tui.rs` has **zero** unwraps.
- **cabinet-tui is split-brain.** `handle.rs` wires two disconnected stores into
  one binary:
  ```rust
  let store = Store::from_env().ok();   // TUI  → linkding REST
  let pool  = get_db_pool(db_path)…;    // CLI  → local SQLite
  BmmCommand::Tui => unreachable!("handled before pool init as a pure linkding client")
  ```
  `bmm save <url>` writes to SQLite; the TUI reads linkding. **They never see each
  other.** The code comments call it a "documented follow-up", but as it stands
  it is a user-visible data-loss-shaped bug. bkmk routes both CLI and TUI through
  one `Store` trait (`store.rs`) and has no such split.

### 3.2 Tests — **cabinet-tui wins on breadth, bkmk is clean**

| | bkmk | cabinet-tui |
|---|---|---|
| Tests | 35 (unit only) | 150 (96 unit + 54 insta snapshot integration) |
| Result | all green | all green* |
| Kinds | unit | unit + CLI snapshot + static fixtures |

*The 54 "failures" seen on first run were an artifact of a broken `LD_PRELOAD`
(`libmimalloc.so` missing) leaking into stderr and busting every snapshot.
`env -u LD_PRELOAD cargo test` → all pass. Not a code defect.

bkmk's coverage is **thin** (35 tests / 5k LOC, no integration/CLI-level tests).
This is its biggest quality gap — see plan §5.

### 3.3 Performance — **roughly even; each has one own-goal**

- bkmk: no async runtime; `rusqlite` (bundled SQLite + **FTS5**) + `ureq`
  blocking HTTP; scraping on plain threads. 352 crates. FTS5 delegation for
  search is the right call.
- cabinet-tui: `sqlx` + tokio + `reqwest`. 459 crates. Upstream bmm has published
  benchmarks beating buku, so the SQLite path is genuinely tuned — **but** the
  linkding path added a regression: `store.rs` pulls up to `AGG_CAP = 10_000`
  bookmarks over HTTP to aggregate tags client-side, where SQLite did it in one
  indexed query.

**bkmk's own-goals (both easy fixes):**
1. `Cargo.toml` sets `opt-level = "z"` (optimize for *size*) while the README
   sells "fast". `z` disables vectorization/most inlining. Use `opt-level = 3`
   with the existing `lto = true`.
2. `panic = "abort"` means any panic exits with the terminal still in raw mode,
   corrupting the user's shell. Either drop it or install a
   terminal-restoring panic hook.

### 3.4 Features

**Overlap:** local SQLite store, linkding backend, tags, folders (different
encodings), image preview, metadata scraping, import.

**bkmk only:** unified `Store` trait across both backends · export (Netscape HTML
+ Firefox JSON) · `doctor` connectivity command · local image cache · **SSRF
guard on image fetch** (`blocks_local_hosts`, `trusted_image_host`) · explicit
`BKMK_LINKDING_INSECURE` TLS opt-in · config file at mode `0600`.

**cabinet-tui only:** full CLI surface (`save`, `save-all`, `search`, `list`,
`show`, `delete`, `tags …`) with machine-readable formats · CSV/JSON/HTML/txt
import with fixtures · clipboard (`arboard`) · insta snapshot tests over CLI
output.

**Folder encodings are mutually incompatible:**
- bkmk: `folder.music.rock` — reserved `folder.` tag prefix, leaf-only, parents
  rebuilt client-side. Stays within `[a-z0-9_.-]`; normalization-safe.
- cabinet-tui: `/work/projects/alpha` — leading `/` marks a folder path. Its own
  `DESIGN.md` flags the unverified risk: *"Verify `/` survives linkding's tag
  normalizer."* No evidence it was verified; linkding normalizes aggressively.

bkmk's encoding is the safer of the two.

### 3.5 Security — **bkmk wins**

bkmk actively defends the two risky surfaces a bookmark tool has:
- **SSRF**: preview-image fetches are blocked from local/private hosts unless the
  host is the trusted, user-configured server (`scrape.rs` `is_local_host`,
  `cache_image_scoped`).
- **URL sanitization**: scheme allowlist (rejects `javascript:` etc.), credential
  stripping, tracking-param removal — all unit-tested.
- **TLS**: verification on by default; self-signed is an explicit env opt-in.
- **Secrets**: config file forced to `0600`.

cabinet-tui inherits bmm's sanitization but has no SSRF guard on its image path.

### 3.6 Maintenance — **cabinet-tui wins, but with fork debt**

cabinet-tui inherits real infrastructure: CVE audit CI, license policy
(`deny.toml`), perf-regression gating, signed multi-platform releases, pinned
toolchain, CHANGELOG. bkmk has **none** of this.

But the fork carries the usual cost: diverged from an upstream that still ships
(v0.3.1, May 2026), **no local git history** recording the changes, and a
half-finished CLI→Store migration. Pulling upstream fixes now means hand-merging
against a `store.rs` refactor upstream has never seen.

And bkmk being **outside version control at all** is the more urgent risk: 5k LOC,
no history, no remote — one `rm -rf` from gone.

---

## 4. Verdict

**Keep `bkmk` as the primary; harvest tooling and CLI surface from cabinet-tui.**

Rationale: architecture is the expensive thing to get right, and bkmk already has
it — one coherent `Store` trait, disciplined error handling (≈2 prod unwraps),
real security hardening, the safer folder encoding. cabinet-tui's advantages
(tests, CI, CLI breadth) are all *additive* work with no design risk, whereas
fixing cabinet-tui means finishing an abandoned migration against an
un-updatable fork.

---

## 5. Improvement plan for bkmk

Ordered by payoff-to-effort. Items 1–4 are hygiene; 5–7 close the real gaps;
8+ are reference-inspired features.

### Phase 0 — stop the bleeding (minutes)
1. **`git init` + first commit + push to a remote.** Non-negotiable; do it before
   anything else.

### Phase 1 — cheap correctness/perf wins (hours)
2. **`opt-level = "z"` → `3`** in `[profile.release]` (keep `lto`, `codegen-units=1`).
3. **Remove `panic = "abort"`** _or_ install a panic hook that runs
   `disable_raw_mode()` + leaves the alt-screen before printing, so a panic can't
   wreck the user's terminal.
4. **Adopt cabinet-tui's lint gate**: add to `Cargo.toml`
   ```toml
   [lints.clippy]
   unwrap_used = "deny"
   expect_used = "deny"
   ```
   bkmk already passes this in spirit (2 prod sites) — annotate those two with
   `#[allow(clippy::…)]` + a justification and the gate is free insurance forever.

### Phase 2 — the maintenance floor (days)
5. **Port CI.** cabinet-tui's `main.yml`, `audit.yml` (cargo-deny/audit) and a
   `deny.toml` transfer almost verbatim. Add fmt + clippy + test on push.
6. **Add integration tests.** Port the `insta` + `insta-cmd` snapshot pattern.
   Cover: import round-trip, export round-trip, `doctor`, sanitize edge cases,
   folder encode/decode against **a real linkding instance** (see §6). Target
   parity with cabinet-tui's ~54 integration tests. This is bkmk's #1 quality gap.
7. **Set up release tooling** (cargo-dist or a simple release workflow) and start
   a `CHANGELOG.md`. Cut a real `0.1.0` tag.

### Phase 3 — close feature gaps vs cabinet-tui/buku (weeks)
8. **Expand the CLI surface.** bkmk has `import/add/scrape/list/export/doctor/
   config`; add `search`, `show`, `delete`, `tags list|rename|delete` with
   `--format json` output. This is cabinet-tui's most valuable asset and makes
   bkmk scriptable/pipe-friendly.
9. **Browser auto-import** (buku's headline feature): read Firefox/Chrome/Chromium/
   Brave/Edge bookmark DBs directly, not just exported HTML/JSON. Big usability win.
10. **Richer search**: expose FTS5 you already have as substring + prefix + tag
    filters; consider a buku-style regex mode.

### Phase 4 — differentiators from the reference survey (optional)
11. **Shell integration** (from `bm`): a `bkmk get <query>` that prints a URL for
    `$(...)` capture, plus a shipped shell function.
12. **Cached-page / archive** (from buku's Wayback browsing + gosuki's archiving):
    optionally snapshot page text at save time for offline/rot-proof reading.
13. **Sync helpers** (from tuibookie): the linkding backend already gives
    multi-device sync; document it as the recommended path and add a Gist/git
    export target for the SQLite-only users.

---

## 6. Two things to verify before trusting either folder model
- Does linkding's tag normalizer **preserve bkmk's `folder.` prefix** round-trip
  against a live server? README claims yes; only encode/decode *unit* tests exist,
  no end-to-end check.
- Does linkding preserve cabinet-tui's **`/` delimiter**? Its own DESIGN.md never
  confirmed this; treat cabinet-tui's folders as unproven until it's tested.

---

## Appendix — quick facts
- bkmk deps: 352 crates · cabinet-tui: 459 crates.
- bkmk tests: 35 (unit) · cabinet-tui: 150 (96 unit + 54 snapshot), all green
  once `LD_PRELOAD` is unset.
- bkmk prod `unwrap`/`expect`: 2 (both safe) · in-test: ~100.
- Both build clean; cabinet-tui has 5 trivial clippy warnings, bkmk has none.
