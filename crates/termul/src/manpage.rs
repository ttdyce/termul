pub fn render_man_page() -> String {
    let version = env!("CARGO_PKG_VERSION");
    r#".TH TERMUL 1 "2026-12-14" "termul __VERSION__" "User Commands"
.SH NAME
termul \- local-first Unix terminal multiplexer with browser-grade tabs, BSP splits, and zero-setup SSH context
.SH SYNOPSIS
.B termul
[\fB\-\-allow\-nested\fR]
[\fICOMMAND\fR]
.SH DESCRIPTION
.B termul
is a local-first, Unix-only terminal multiplexer featuring browser-style tabs, pinned tabs, binary-space-partitioned (BSP) splits, zero-setup SSH host detection, SQLite-backed persistence and tab archiving, scrollback navigation and search, and a keyboard-driven command palette.
.PP
When invoked with no subcommand,
.B termul
attaches interactively to the default window (auto-starting the background daemon if needed).
.SH GLOBAL OPTIONS
.TP
.B \-\-allow\-nested
Allow launching an interactive client inside an existing termul session (also honored when
.B TERMUL_ALLOW_NESTED=1
is set).
.TP
.BR \-h ", " \-\-help
Print help information.
.TP
.BR \-V ", " \-\-version
Print version information.
.SH COMMANDS
.TP
.BR "attach" " [" \fIWINDOW\fR "] (alias: " "a" ")"
Attach to an existing window, or the default window if omitted. Fails if a named window does not exist.
.TP
.BR "new" " [" \fIWINDOW\fR "]"
Create or attach to a named window.
.TP
.B daemon
Run the background Unix-socket daemon in the foreground.
.TP
.B ls
List windows, active tabs, saved favorites, and archived tabs.
.TP
.B kill\-server
Stop the running daemon cleanly, checkpointing state to SQLite.
.TP
.BR "setup\-keys" " [" "\-\-apply" "] " \fITERMINAL\fR
Print or apply terminal key-passthrough configuration for macOS Cmd shortcuts (\fBghostty\fR, \fBwezterm\fR, \fBkitty\fR, \fBalacritty\fR, \fBiterm2\fR).
.TP
.BR "tab new" " [" "\-\-title " \fITITLE\fR "] [" "\-\-cmd " \fIARGS...\fR "]"
Create a new tab in the current window, optionally running a command.
.TP
.B tab pin\-all
Pin all active tabs in the current window.
.TP
.BR "window list" " (alias: " "win ls" ")"
List all windows.
.TP
.BR "window new" " [" "\-\-attach" "] " \fINAME\fR
Create a new window (and optionally attach).
.TP
.BR "window switch" " [" "\-\-attach" "] " \fINAME\fR
Switch to an existing window.
.TP
.BR "window rename" " [" "\-\-window " \fIOLD\fR "] [" \fIOLD\fR "] " \fINEW\fR
Rename an existing window.
.TP
.BR "window delete" " [" "\-\-force" "] [" \fIWINDOW\fR "] (alias: " "win rm" ")"
Delete a window and close its tabs.
.TP
.B window last
Switch to the previously active window.
.TP
.BR "split" " [" "\-\-horizontal" "|" "\-\-vertical" "]"
Split the active pane horizontally (side-by-side) or vertically (top/bottom).
.TP
.B archive
Archive the currently active tab.
.TP
.BR "favorite" " " \fIlist|save|spawn|rename|delete\fR " (alias: " "fav" ")"
Manage saved workspace favorite blueprints.
.TP
.BR "ssh" " " \fIALIAS\fR
Launch a new tab connected to an SSH host alias from \fI~/.ssh/config\fR.
.TP
.B reload\-config
Reload \fI~/.config/termul/config.toml\fR on the running daemon.
.TP
.BR "status\-bar" " " \fItop|bottom|left|right\fR " (alias: " "bar" ")"
Move the status/tab bar to \fBtop\fR, \fBbottom\fR, \fBleft\fR, or \fBright\fR.
.TP
.BR "keys" " (aliases: " "shortcuts" ", " "keybindings" ")"
Display all configured key bindings (keyboard shortcuts). Inside an interactive session, open the searchable shortcuts overlay with
.B Ctrl+Space ?
or from the Command Palette (\fBKeyboard Shortcuts\fR).
.TP
.B man
Print the generated roff manual page to standard output. Regenerate \fIman/termul.1\fR before every release with:
.RS
\fBcargo run \-p termul \-\- man > man/termul.1\fR
.RE
.SH KEY BINDINGS
The default command prefix is
.B Ctrl+Space
(press twice to pass Ctrl+Space through to the active pane).
.SS Direct Shortcuts
.TP
.B Shift+Cmd+P
Open the Command Palette.
.TP
.B Cmd+P
Open the Quick Switcher (hold Cmd and press P / Shift+P to cycle items, release Cmd to switch).
.TP
.B Cmd+F
Search scrollback (bottom-up by default).
.TP
.B Cmd+T
Create a new tab.
.TP
.B Cmd+,
Open the Settings dialog.
.TP
.BR Shift+Left " / " Shift+Right
Focus the previous or next tab.
.TP
.BR Ctrl+Shift+Left " / " Ctrl+Shift+Right
Switch to the previous or next window.
.TP
.B Opt+Tab
Switch to the last used window.
.SS Prefix Chords (Ctrl+Space ...)
.TP
.BR "c" " / " "x" " / " "r"
Create new tab / close split or tab / rename active tab.
.TP
.BR "\e" " or " "v" " / " "\-" " or " "s"
Split right (horizontal) / split down (vertical).
.TP
.BR "h" ", " "j" ", " "k" ", " "l" " or Arrow keys"
Focus adjacent split.
.TP
.BR "H" ", " "J" ", " "K" ", " "L"
Resize active split.
.TP
.BR "z" " / " "i" " / " "*"
Zoom split / pin or unpin tab / save tab as favorite.
.TP
.BR "a" " / " "A"
Archive active tab / open Archive Drawer.
.TP
.BR "{" " / " "}" " or " "]" " / " "1\-9" ", " "0" " / " "Tab"
Previous tab / next tab / focus tab N or last / last used tab.
.TP
.BR "w" " / " "W" " / " "R" " / " "X" " / " "(" " / " ")"
Window switcher / create / rename / delete / prev window / next window.
.TP
.BR "p" " / " ":" " or " "Space" " / " "?"
Quick Switcher / Command Palette / Keyboard Shortcuts overlay.
.TP
.BR "[" " / " "PageUp" " / " "/" " / " "d"
Enter Scrollback Mode at viewport / enter Scrollback Mode and page up / search scrollback / detach client.
.SS Scrollback Mode
Enter with
.B Ctrl+Space [
or
.BR "Ctrl+Space PageUp" .
Supports vi navigation and optional numeric counts:
.TP
.BR "h j k l" " / Arrows / " "w b e W B E"
Move cursor by character or word/WORD.
.TP
.BR "0 Home ^ _ $ End" " / " "{ }" " / " "%"
Line start/first-non-blank/end, paragraph up/down, matching bracket.
.TP
.BR "H M L" " / " "g G [n]g [n]G" " / " "Ctrl+Home Ctrl+End"
Viewport top/middle/bottom and history top/bottom/line jumps.
.TP
.BR "PageUp PageDown Ctrl+b Ctrl+f" " / " "Ctrl+u Ctrl+d" " / " "Ctrl+y Ctrl+e"
Page, half-page, and single-line viewport scrolling.
.TP
.BR "f F t T <ch>" " / " ";" " / " ","
Find character on line, repeat forward, or repeat backward.
.TP
.BR "Cmd+F ? /" " / " "n N"
Search scrollback (defaults bottom-up for Cmd+F and ?) and step next/previous match.
.TP
.BR "v Space" " / " "V" " / " "Ctrl+v" " / " "o" " / " "y yy Y Enter"
Character, line, or block visual selection, swap anchor, copy to clipboard, or exit (\fBq\fR / \fBEsc\fR / \fBCtrl+C\fR).
.SS Search & Text Input
.PP
Scrollback search highlights matches bottom-up from the latest output: press
.B Enter
or
.B Up
to jump to the next older match, and
.B Shift+Enter
or
.B Down
to return to the previous newer match. Dragging across a split while searching selects and copies text without closing search.
.PP
All text inputs and forwarded shell prompts support cursor movement and editing via
.BR Left / Right ,
.BR Home / End ,
.BR Opt+Left / Right ,
.BR Cmd+Left / Right ,
.BR Backspace / Delete ,
.BR Opt+Backspace / Delete ,
and
.BR Cmd+Backspace / Delete .
.SH FILES
.TP
.I ~/.config/termul/config.toml
User configuration (theme, status bar placement/width, Nerd Fonts, key bindings, archive timeouts, SSH badges).
.TP
.I ~/.ssh/config
SSH host aliases discovered automatically for Quick Switcher and \fBtermul ssh\fR.
.TP
.I man/termul.1
Generated Unix man page bundled in the repository.
"#
    .replace("__VERSION__", version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn man_page_file_matches_generator() {
        let generated = render_man_page();
        let bundled = include_str!("../../../man/termul.1");
        assert_eq!(
            bundled, generated,
            "man/termul.1 is out of date; regenerate with `cargo run -p termul -- man > man/termul.1`"
        );
        assert!(generated.contains(".TH TERMUL 1"));
        assert!(generated.contains("keys"));
        assert!(generated.contains("Scrollback Mode"));
    }
}
