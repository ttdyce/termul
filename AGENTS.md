# termul Project Conventions

## Text Input & Cursor Movement
- All UI text inputs in `termul` MUST use `termul_client::overlays::TextInput` (never raw `String` push/pop).
- Every text input MUST support full cursor movement and editing:
  - `Left` / `Right` (character step), `Home` / `End`
  - `Opt+Left` / `Opt+Right` (and `Alt+b` / `Alt+f`, `Ctrl+Left` / `Ctrl+Right`) for word movement
  - `Cmd+Left` / `Cmd+Right` (and `Ctrl+a` / `Ctrl+e`) for line start / end
  - `Backspace` / `Delete` (character delete)
  - `Opt+Backspace` / `Ctrl+w` (delete word left) and `Opt+Delete` / `Alt+d` (delete word right)
  - `Cmd+Backspace` / `Ctrl+u` (delete to line start) and `Cmd+Delete` / `Ctrl+k` (delete to line end)
- Modal and floating search pill renderers MUST render `TextInput::visible_window(...)` so the terminal cursor tracks the edit position accurately with horizontal scrolling.
- Forwarded PTY input (`encode_key_event`) MUST also translate `Opt`/`Cmd` + Arrows, `Backspace`, and `Delete` into standard terminal editing sequences.

## Man Page Generation Before Release
- Before releasing any new version of `termul` (or after modifying CLI subcommands, key bindings, or configuration options), regenerate `man/termul.1`:
  ```sh
  cargo run -p termul -- man > man/termul.1
  ```
- Confirm `cargo test` passes the man-page sync check (`man_page_file_matches_generator`).
