# bkmk

A fast, keyboard-driven **TUI bookmark manager** for the terminal — folders &
subfolders, tags, image previews, metadata scraping, and one-command import
from your browser.

Built in Rust with [ratatui](https://ratatui.rs) +
[ratatui-image](https://github.com/benjajaja/ratatui-image). Runs fully
standalone on a bundled-SQLite file, **or** as a front-end to a self-hosted
[linkding](https://github.com/sissbruecker/linkding) server so the terminal, the
browser extension and your phone all share one store.

No async runtime, no cloud dependency — one static binary.

## Why these libraries

This project grew out of comparing the bookmark/TUI tools in `references/`. The
strongest, most maintainable combination for the goals (security, stability,
maintenance, portability, minimalism):

| Concern            | Library                     | Rationale |
|--------------------|-----------------------------|-----------|
| TUI + keyboard     | `ratatui` + `crossterm`     | Mature, widely used, stable API |
| Image preview      | `ratatui-image`             | Kitty / Sixel / iTerm2 graphics, unicode fallback |
| Storage            | `rusqlite` (bundled + FTS5) | Self-contained file DB, no CGO, fast full-text search |
| HTTP (scrape + API)| `ureq` (rustls)             | Blocking, tiny dependency tree, pure-Rust TLS |
| HTML / import      | `scraper` + `serde_json`    | Netscape HTML + Chrome/Firefox JSON |
| Link sanitization  | `url`                       | Scheme allowlist + tracking-param stripping |

There is **no async runtime** — scraping runs on plain threads. This keeps the
dependency tree small and the behaviour easy to reason about.

## Install

```sh
cargo build --release
# binary at target/release/bkmk
```

## Usage

```
bkmk                        # launch the TUI (default)
bkmk import <file>          # import a browser HTML/JSON export
bkmk import <file> --dry-run
bkmk export <file>          # .html (Netscape) or .json (Firefox) — folders + tags
bkmk add <url> -t rust -t lang
bkmk scrape [--all]         # fetch metadata + preview images (headless)
bkmk list                   # print all bookmarks
bkmk doctor                 # check backend connectivity / auth / counts
bkmk config [--show]        # view or set backend settings
```

Data lives at `~/.local/share/bkmk/` (respects `$XDG_DATA_HOME`, or override
with `$BKMK_DATA_DIR`): `bkmk.db`, cached previews in `images/`, and settings in
`config` (mode `0600`).

## Backends

### SQLite (default)

Fully local and standalone. Folders and subfolders are first-class. Nothing
leaves your machine.

### linkding (optional)

Point bkmk at a self-hosted linkding server and the TUI becomes one more client
of it, alongside linkding's official browser extension and installable PWA.

Configure it **in the TUI** — press `S`, enter the server URL, then the API
token (from linkding's *Settings → Integrations*). Or from the shell:

```sh
bkmk config --backend linkding --url https://linkding.example.com --token YOUR_TOKEN
bkmk doctor    # verify
```

Environment variables override the settings file:
`BKMK_BACKEND=linkding`, `BKMK_LINKDING_URL`, `BKMK_LINKDING_TOKEN`.

**Folders on a tag-only server.** linkding has no folders, only flat lowercased
tags. bkmk encodes each folder path as one reserved tag:

```
folder.music         ->  folder "music"
folder.music.rock    ->  "rock", nested under "music"
```

Only the leaf tag is stored; parents are rebuilt client-side. Any tag *without*
the `folder.` prefix is a normal tag. Because linkding lowercases tags and
forbids spaces, folder names round-trip as slugs (`My Music` → `my-music`).

Two limitations worth knowing: an **empty** folder cannot persist server-side
(linkding folders exist only as tags on bookmarks), and preview images are
cached per session. Press `F5` to re-read the server and pick up changes made in
the browser or on mobile.

**Self-signed TLS:** set `BKMK_LINKDING_INSECURE=1` to accept an invalid
certificate. Verification is on by default; this is an explicit opt-in.

## Importing from a browser

Export your bookmarks and import them — folder structure and tags are preserved:

- **Firefox / Chrome / Edge / Safari** → *Bookmarks → Export to HTML* → `bkmk import bookmarks.html`
- **Chrome/Chromium/Brave/Edge** JSON `Bookmarks` file → `bkmk import Bookmarks`
- **Firefox** JSON backup (`bookmarks-*.json`) → `bkmk import bookmarks.json`

Folders become real folders; browser tags become tags. Entries with an unsafe
scheme (e.g. a `javascript:` bookmarklet) are skipped and counted. Individual
failures never abort the batch. `bkmk export` writes the same formats back, so
exports round-trip through the importer.

## Keybindings

| Key         | Action |
|-------------|--------|
| `j` / `k`   | Move down / up in the focused pane |
| `g` / `G`   | Jump to top / bottom |
| `Tab`, `h`/`l` | Switch pane (sidebar ↔ bookmarks) |
| `Enter`     | Focus list (from sidebar) / open bookmark |
| `o`         | Open the selected bookmark in the browser |
| `a`         | Add a URL (auto-scrapes title/description/image) |
| `e`         | Edit tags — with a selection, *adds* tags to all marked |
| `m`         | Move to a folder (`a/b` path, empty = Unfiled) |
| `r`         | Re-scrape the selected bookmark |
| `n`         | New folder (nested under the selected folder) |
| `R`         | Rename the selected folder **or tag** (renaming onto an existing tag merges) |
| `d`         | Delete selected/marked bookmarks, or folder (bookmarks kept) |
| `u`         | Undo the last delete |
| `Space`     | Mark / unmark a bookmark for bulk actions |
| `Esc`       | Clear the selection / close popup |
| `/`         | Full-text search |
| `S`         | Settings — set the linkding URL + API key |
| `F5`        | Refresh from the backend |
| `?`         | Toggle help |
| `q`         | Quit |

## Security notes

- **Scheme allowlist:** only `http(s)` URLs are ever stored or opened. Dangerous
  schemes (`javascript:`, `data:`, `file:` …) are rejected. Sanitization runs at
  the **storage boundary** in both backends, so nothing unsafe is persisted or
  pushed to a shared server regardless of the code path.
- **Credential stripping:** embedded `user:pass@` credentials are removed.
- **Tracking removal:** `utm_*`, `fbclid`, `gclid`, and similar params are dropped.
- **Bounded fetches:** hard timeouts, a redirect cap, and size limits on HTML
  (4 MiB) and images (8 MiB).
- **Bounded storage:** titles, descriptions and tags are length-clamped and
  stripped of control characters.
- **Image validation:** downloaded images are decoded and re-encoded before
  caching, so arbitrary bytes are never persisted as an "image".
- **SSRF guard:** obvious loopback / private-range hosts are refused when
  fetching. The guard is relaxed for exactly one host — your configured linkding
  server — since self-hosted instances usually live on a LAN. (It does not
  resolve DNS, so it is a guard, not a full defense.)
- **Token storage:** the API token is written to `config` with mode `0600` and
  masked in all output.

## Development

```sh
cargo test          # unit + in-process mock-server integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt --all
```

The linkding REST client is covered by integration tests that run against a
small in-process HTTP server, so no live instance is needed.

## License

MIT — see [LICENSE](LICENSE).
