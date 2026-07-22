# bkmk-linkding for Emacs

An Elfeed-style, three-pane Linkding client that shares bkmk's `folder.*`
pseudo-folder format. It keeps bookmarks separate from Elfeed's RSS database,
while using the same navigation model: folders/tags on the left, entries in the
middle, and details on the right.

## Setup

Add this directory to `load-path`, configure the server, and bind the launcher:

```elisp
(use-package bkmk-linkding
  :load-path "/path/to/bkmk/emacs"
  :commands bkmk-linkding
  :custom (bkmk-linkding-url "https://links.example.com")
  :bind ("C-c b" . bkmk-linkding))
```

Put the Linkding API token in `~/.authinfo.gpg` (or another auth-source):

```text
machine links.example.com port 443 login linkding password API_TOKEN
```

If auth-source has no matching entry, the package reuses the token in bkmk's
mode-0600 data config (`~/.local/share/bkmk/config`) by default. Set
`bkmk-linkding-bkmk-config-file` to `nil` to disable that fallback.

Run `M-x bkmk-linkding`. Folder paths are stored as one reserved tag, matching
the terminal client: `folder.tech.emacs` renders as `tech / emacs`. Ordinary
Linkding tags remain tags.

Folders start collapsed. Click a folder (or press `RET`) to expand/collapse it,
show its bookmarks, and restrict the Tags section to tags used in that folder.
Clicking a tag then shows only matching bookmarks inside the current folder.
When Evil is installed, the package makes these application bindings override
Evil's normal-state motion bindings, so `RET` selects rather than moving down.

## Keys

| Key | Action |
|---|---|
| `j` / `k`, `g` / `G` | Move through the active pane |
| `h` / `l`, `TAB` | Move between panes / show preview |
| `RET` | Select a sidebar filter or show a bookmark |
| `o`, `y` | Open or copy URL |
| `a`, `E`, `e` | Add, edit metadata, or edit tags |
| `m` | Move to a pseudo-folder (`parent/child`) |
| `d`, `u` | Delete or restore the last bookmark deletion |
| `/`, `r` | Server search or full refresh |
| `q`, `?` | Quit or show mode help |

In the sidebar, `R` renames a folder/tag everywhere and `d` removes it from
all affected bookmarks. `n` explains Linkding's empty-folder limitation; move
a bookmark with `m` to materialize a new folder.

The client uses only built-in Emacs libraries. Linkding remains the source of
truth, so edits made in the browser, mobile UI, TUI, or Emacs converge after
`r`.
