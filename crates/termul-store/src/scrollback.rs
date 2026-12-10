use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::io::Read as _;
use termul_proto::{
    CellColor, FLAG_BOLD, FLAG_DIM, FLAG_INVERSE, FLAG_ITALIC, FLAG_STRIKETHROUGH, FLAG_UNDERLINE,
    FLAG_WIDE_CHAR_SPACER,
};

/// Maximum allowed decompressed byte size for a single split's scrollback snapshot (32 MiB).
pub const MAX_SCROLLBACK_RAW_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCell {
    pub ch: char,
    pub fg: CellColor,
    pub bg: CellColor,
    pub flags: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLine {
    pub cells: Vec<SavedCell>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackSnapshot {
    pub cols: u16,
    pub lines: Vec<SavedLine>,
}

impl ScrollbackSnapshot {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Serializes with postcard and compresses with zstd level 3.
    pub fn compress(&self) -> Result<Vec<u8>> {
        let raw = postcard::to_allocvec(self)?;
        let compressed = zstd::encode_all(raw.as_slice(), 3)?;
        Ok(compressed)
    }

    /// Decompresses zstd payload (bounded to `MAX_SCROLLBACK_RAW_BYTES` to prevent zstd bombs)
    /// and deserializes postcard snapshot, rejecting trailing unread bytes.
    pub fn decompress(bytes: &[u8]) -> Result<Self> {
        let decoder = zstd::stream::read::Decoder::new(bytes)?;
        let mut raw = Vec::new();
        decoder
            .take((MAX_SCROLLBACK_RAW_BYTES + 1) as u64)
            .read_to_end(&mut raw)?;
        if raw.len() > MAX_SCROLLBACK_RAW_BYTES {
            anyhow::bail!(
                "scrollback snapshot exceeds maximum decompressed size ({MAX_SCROLLBACK_RAW_BYTES} bytes)"
            );
        }
        let (snap, rest) = postcard::take_from_bytes::<Self>(&raw)?;
        if !rest.is_empty() {
            anyhow::bail!(
                "scrollback snapshot contains {} trailing unread bytes",
                rest.len()
            );
        }
        Ok(snap)
    }

    /// Converts the saved scrollback + screen lines into an ANSI truecolor byte stream
    /// suitable for replaying into a fresh VT grid to hydrate history.
    pub fn to_ansi_bytes(&self) -> Vec<u8> {
        if self.lines.is_empty() {
            return Vec::new();
        }
        let mut out = String::with_capacity(self.lines.len().saturating_mul(64));

        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                out.push_str("\x1b[0m\r\n");
            }

            // Find last non-default cell so we don't emit excessive trailing spaces.
            let last_sig = line
                .cells
                .iter()
                .rposition(|c| {
                    c.ch != ' '
                        || c.fg != CellColor::Default
                        || c.bg != CellColor::Default
                        || (c.flags & !FLAG_WIDE_CHAR_SPACER) != 0
                })
                .map(|i| i + 1)
                .unwrap_or(0);

            let mut cur_fg = CellColor::Default;
            let mut cur_bg = CellColor::Default;
            let mut cur_flags = 0u16;

            for cell in &line.cells[..last_sig] {
                if (cell.flags & FLAG_WIDE_CHAR_SPACER) != 0 {
                    continue;
                }
                let style_flags = cell.flags
                    & (FLAG_BOLD
                        | FLAG_DIM
                        | FLAG_ITALIC
                        | FLAG_UNDERLINE
                        | FLAG_INVERSE
                        | FLAG_STRIKETHROUGH);

                if style_flags != cur_flags || cell.fg != cur_fg || cell.bg != cur_bg {
                    out.push_str("\x1b[0");
                    if (style_flags & FLAG_BOLD) != 0 {
                        out.push_str(";1");
                    }
                    if (style_flags & FLAG_DIM) != 0 {
                        out.push_str(";2");
                    }
                    if (style_flags & FLAG_ITALIC) != 0 {
                        out.push_str(";3");
                    }
                    if (style_flags & FLAG_UNDERLINE) != 0 {
                        out.push_str(";4");
                    }
                    if (style_flags & FLAG_INVERSE) != 0 {
                        out.push_str(";7");
                    }
                    if (style_flags & FLAG_STRIKETHROUGH) != 0 {
                        out.push_str(";9");
                    }
                    match cell.fg {
                        CellColor::Default => {}
                        CellColor::Indexed(i) => {
                            let _ = write!(out, ";38;5;{i}");
                        }
                        CellColor::Rgb(r, g, b) => {
                            let _ = write!(out, ";38;2;{r};{g};{b}");
                        }
                    }
                    match cell.bg {
                        CellColor::Default => {}
                        CellColor::Indexed(i) => {
                            let _ = write!(out, ";48;5;{i}");
                        }
                        CellColor::Rgb(r, g, b) => {
                            let _ = write!(out, ";48;2;{r};{g};{b}");
                        }
                    }
                    out.push('m');
                    cur_fg = cell.fg;
                    cur_bg = cell.bg;
                    cur_flags = style_flags;
                }

                // Sanitize C0/C1 control characters so saved cells cannot inject VT escape sequences.
                let ch = if cell.ch.is_control() { ' ' } else { cell.ch };
                out.push(ch);
            }
        }

        out.push_str("\x1b[0m\r\n");
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_decompress_and_ansi_roundtrip() {
        let snap = ScrollbackSnapshot {
            cols: 80,
            lines: vec![
                SavedLine {
                    cells: vec![
                        SavedCell {
                            ch: 'O',
                            fg: CellColor::Rgb(10, 200, 30),
                            bg: CellColor::Default,
                            flags: FLAG_BOLD,
                        },
                        SavedCell {
                            ch: 'K',
                            fg: CellColor::Rgb(10, 200, 30),
                            bg: CellColor::Default,
                            flags: FLAG_BOLD,
                        },
                    ],
                },
                SavedLine {
                    cells: vec![SavedCell {
                        ch: '2',
                        fg: CellColor::Indexed(4),
                        bg: CellColor::Default,
                        flags: 0,
                    }],
                },
            ],
        };

        let blob = snap.compress().unwrap();
        let decoded = ScrollbackSnapshot::decompress(&blob).unwrap();
        assert_eq!(snap, decoded);

        let ansi = String::from_utf8(decoded.to_ansi_bytes()).unwrap();
        assert!(ansi.contains("38;2;10;200;30mOK"));
        assert!(ansi.contains("38;5;4m2"));
    }

    #[test]
    fn rejects_zstd_decompression_bomb_and_trailing_bytes() {
        // Compress 33 MiB of zeros (~a few KB compressed) and ensure decompress refuses it.
        let bomb_raw = vec![0u8; MAX_SCROLLBACK_RAW_BYTES + 1024 * 1024];
        let bomb_compressed = zstd::encode_all(bomb_raw.as_slice(), 1).unwrap();
        assert!(bomb_compressed.len() < 100_000);
        let err = ScrollbackSnapshot::decompress(&bomb_compressed).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum decompressed size"));

        // Trailing bytes after valid postcard payload are rejected.
        let snap = ScrollbackSnapshot::default();
        let mut raw = postcard::to_allocvec(&snap).unwrap();
        raw.extend_from_slice(&[0xAA, 0xBB]);
        let blob = zstd::encode_all(raw.as_slice(), 1).unwrap();
        let err = ScrollbackSnapshot::decompress(&blob).unwrap_err();
        assert!(err.to_string().contains("trailing"));
    }

    #[test]
    fn sanitizes_control_chars_in_ansi_replay() {
        let snap = ScrollbackSnapshot {
            cols: 80,
            lines: vec![SavedLine {
                cells: vec![
                    SavedCell {
                        ch: '\x1b',
                        fg: CellColor::Default,
                        bg: CellColor::Default,
                        flags: 0,
                    },
                    SavedCell {
                        ch: ']',
                        fg: CellColor::Default,
                        bg: CellColor::Default,
                        flags: 0,
                    },
                    SavedCell {
                        ch: '\x07',
                        fg: CellColor::Default,
                        bg: CellColor::Default,
                        flags: 0,
                    },
                    SavedCell {
                        ch: '\u{009b}',
                        fg: CellColor::Default,
                        bg: CellColor::Default,
                        flags: 0,
                    },
                    SavedCell {
                        ch: 'X',
                        fg: CellColor::Default,
                        bg: CellColor::Default,
                        flags: 0,
                    },
                ],
            }],
        };

        let ansi = String::from_utf8(snap.to_ansi_bytes()).unwrap();
        // Only the final reset escape should exist; injected ESC/BEL/CSI must be replaced by spaces.
        assert_eq!(ansi, " ]  X\x1b[0m\r\n");
    }
}
