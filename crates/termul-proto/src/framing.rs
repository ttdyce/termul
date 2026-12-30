use serde::{de::DeserializeOwned, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const INITIAL_READ_CAP: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("postcard serialization error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("frame exceeds maximum size ({0} bytes)")]
    TooLarge(usize),
    #[error("frame contains {0} trailing unread bytes")]
    TrailingBytes(usize),
}

const MAX_REUSABLE_BUF_CAP: usize = 64 * 1024;

/// Writes a single `u32` LE length-prefixed postcard frame reusing `buf` (zero steady-state
/// allocations and a single `write_all` syscall).
pub async fn write_frame_buf<W, T>(
    writer: &mut W,
    msg: &T,
    buf: &mut Vec<u8>,
) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    buf.clear();
    buf.extend_from_slice(&[0u8; 4]);
    let mut out = std::mem::take(buf);
    out = postcard::to_extend(msg, out)?;
    let payload_len = out.len() - 4;
    if payload_len > MAX_FRAME_BYTES {
        out.clear();
        if out.capacity() > MAX_REUSABLE_BUF_CAP {
            out.shrink_to(MAX_REUSABLE_BUF_CAP);
        }
        *buf = out;
        return Err(FrameError::TooLarge(payload_len));
    }
    out[0..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let res = async {
        writer.write_all(&out).await?;
        writer.flush().await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    if out.capacity() > MAX_REUSABLE_BUF_CAP {
        out.shrink_to(MAX_REUSABLE_BUF_CAP);
    }
    *buf = out;
    res?;
    Ok(())
}

/// Writes a single `u32` LE length-prefixed postcard frame in one coalesced write.
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut buf = Vec::new();
    write_frame_buf(writer, msg, &mut buf).await
}

/// Reads a single `u32` LE length-prefixed postcard frame reusing `buf`.
/// Returns `Ok(None)` ONLY on clean 0-byte EOF before the length header; truncated headers,
/// truncated payloads, oversized frames, and trailing unread bytes all return `Err`.
pub async fn read_frame_buf<R, T>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Option<T>, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    let first_n = reader.read(&mut len_buf[..1]).await?;
    if first_n == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut len_buf[1..]).await?;

    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }

    // Read incrementally with a capped initial capacity so a 4-byte header cannot force
    // eager multi-megabyte allocation before bytes actually arrive.
    buf.clear();
    let target_cap = len.min(INITIAL_READ_CAP);
    if buf.capacity() < target_cap {
        buf.reserve(target_cap - buf.capacity());
    }
    let mut limited = (&mut *reader).take(len as u64);
    limited.read_to_end(buf).await?;
    if buf.len() != len {
        return Err(FrameError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "truncated frame payload: expected {len} bytes, got {}",
                buf.len()
            ),
        )));
    }

    let (msg, rest) = postcard::take_from_bytes(buf)?;
    let trailing = rest.len();
    if buf.capacity() > MAX_REUSABLE_BUF_CAP {
        buf.shrink_to(MAX_REUSABLE_BUF_CAP);
    }
    if trailing != 0 {
        return Err(FrameError::TrailingBytes(trailing));
    }
    Ok(Some(msg))
}

/// Reads a single `u32` LE length-prefixed postcard frame.
/// Returns `Ok(None)` ONLY on clean 0-byte EOF before the length header; truncated headers,
/// truncated payloads, oversized frames, and trailing unread bytes all return `Err`.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut buf = Vec::new();
    read_frame_buf(reader, &mut buf).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CellColor, CharFindKind, ClientMsg, CommandAction, CursorShape, CursorState, DirtyCell,
        ExtractedItem, ExtractedItemKind, GlobalSearchHit, ScrollbackAction, ScrollbackMotion,
        SearchHit, SearchMode, SearchPreset, ServerMsg, UiSnapshot, FLAG_BOLD, PROTOCOL_VERSION,
    };
    use termul_core::{
        Axis, Config, KeyBindingList, LayoutPreset, NerdFontsMode, PaddingConfig, SplitId, TabId,
        WindowId,
    };

    #[tokio::test]
    async fn round_trip_client_and_server_frames() {
        let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);

        let hello = ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            cols: 120,
            rows: 40,
            window: Some("main".into()),
            create_if_missing: true,
        };
        write_frame(&mut client_stream, &hello).await.unwrap();
        let decoded_h: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(hello, decoded_h);

        let oneshot = ClientMsg::OneShot {
            action: CommandAction::Split(Axis::Horizontal),
        };
        write_frame(&mut client_stream, &oneshot).await.unwrap();
        let decoded_o: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(oneshot, decoded_o);

        let smsg = ServerMsg::GridDamage {
            split_id: SplitId::from("s1"),
            cursor: CursorState {
                col: 4,
                row: 2,
                shape: CursorShape::Block,
                visible: true,
            },
            dirty_cells: vec![DirtyCell {
                col: 0,
                row: 0,
                ch: 'A',
                fg: CellColor::Rgb(255, 128, 0),
                bg: CellColor::Default,
                flags: FLAG_BOLD,
            }],
            display_offset: 100_000,
            history_size: 250_000,
            clear_first: true,
        };
        write_frame(&mut server_stream, &smsg).await.unwrap();
        let decoded_s: ServerMsg = read_frame(&mut client_stream).await.unwrap().unwrap();
        assert_eq!(smsg, decoded_s);

        let sb_enter = ClientMsg::Scrollback {
            split_id: SplitId::from("s1"),
            action: ScrollbackAction::Enter {
                scroll_page_up: true,
            },
        };
        write_frame(&mut client_stream, &sb_enter).await.unwrap();
        let decoded_sb: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(sb_enter, decoded_sb);

        let sb_find = ClientMsg::Scrollback {
            split_id: SplitId::from("s1"),
            action: ScrollbackAction::FindChar {
                kind: CharFindKind::TillForward,
                ch: 'x',
                count: 2,
            },
        };
        write_frame(&mut client_stream, &sb_find).await.unwrap();
        let decoded_find: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(sb_find, decoded_find);

        let sb_motion = ClientMsg::Scrollback {
            split_id: SplitId::from("s1"),
            action: ScrollbackAction::Motion {
                motion: ScrollbackMotion::WordForward,
                count: 3,
            },
        };
        write_frame(&mut client_stream, &sb_motion).await.unwrap();
        let decoded_motion: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(sb_motion, decoded_motion);

        let copy_sel = ClientMsg::CopySelection {
            split_id: SplitId::from("s1"),
            start_col: 4,
            start_row: -42,
            end_col: 18,
            end_row: 3,
        };
        write_frame(&mut client_stream, &copy_sel).await.unwrap();
        let decoded_copy: ClientMsg = read_frame(&mut server_stream).await.unwrap().unwrap();
        assert_eq!(copy_sel, decoded_copy);

        // Verify Config with custom NerdFontsMode, PaddingConfig, KeyBindingList, and PrefixChordsConfig
        // round-trips cleanly via binary postcard.
        for mode in [NerdFontsMode::Auto, NerdFontsMode::True, NerdFontsMode::False] {
            let mut cfg = Config {
                nerd_fonts: mode,
                default_shell: Some("/usr/local/bin/fish".into()),
                set_titles: true,
                use_pane_title: true,
                vim_navigator: true,
                repeat_timeout_ms: 500,
                padding: PaddingConfig {
                    left: 2,
                    right: 3,
                    bottom: 2,
                    top: 1,
                },
                ..Config::default()
            };
            cfg.keys.prev_tab = KeyBindingList::from_slice(&["shift+left", "alt+H"]);
            cfg.keys.prefix_chords.join_pane = KeyBindingList::from_slice(&["j", "@"]);
            let upd = ServerMsg::ConfigUpdated {
                config: Box::new(cfg),
                ssh_hosts: vec!["prod-db".into()],
            };
            write_frame(&mut server_stream, &upd).await.unwrap();
            let dec: ServerMsg = read_frame(&mut client_stream).await.unwrap().unwrap();
            assert_eq!(upd, dec);
        }

        let search_req = ClientMsg::SearchScrollback {
            split_id: SplitId::from("s1"),
            query: "https://.*".into(),
            mode: SearchMode::Preset(SearchPreset::Url),
        };
        write_frame(&mut client_stream, &search_req).await.unwrap();
        assert_eq!(
            read_frame::<_, ClientMsg>(&mut server_stream)
                .await
                .unwrap()
                .unwrap(),
            search_req
        );

        let search_res = ServerMsg::SearchResults {
            split_id: SplitId::from("s1"),
            matches: vec![SearchHit {
                line_offset: -5,
                start_col: 2,
                end_col: 22,
                preview: "see https://example.com".into(),
                matched_text: "https://example.com".into(),
            }],
            error: None,
        };
        write_frame(&mut server_stream, &search_res).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            search_res
        );

        let vis_req = ClientMsg::SearchVisibleSplits {
            query: "warn".into(),
            mode: SearchMode::Plain,
        };
        write_frame(&mut client_stream, &vis_req).await.unwrap();
        assert_eq!(
            read_frame::<_, ClientMsg>(&mut server_stream)
                .await
                .unwrap()
                .unwrap(),
            vis_req
        );

        let vis_res = ServerMsg::VisibleSplitsSearchResults {
            query: "warn".into(),
            mode: SearchMode::Plain,
            results: vec![(
                SplitId::from("s2"),
                vec![SearchHit {
                    line_offset: 3,
                    start_col: 0,
                    end_col: 4,
                    preview: "warn: disk low".into(),
                    matched_text: "warn".into(),
                }],
            )],
            error: None,
        };
        write_frame(&mut server_stream, &vis_res).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            vis_res
        );

        let ext_req = ClientMsg::ExtractPaneItems {
            split_id: SplitId::from("s1"),
        };
        write_frame(&mut client_stream, &ext_req).await.unwrap();
        assert_eq!(
            read_frame::<_, ClientMsg>(&mut server_stream)
                .await
                .unwrap()
                .unwrap(),
            ext_req
        );

        let ext_res = ServerMsg::ExtractedItems {
            split_id: SplitId::from("s1"),
            items: vec![ExtractedItem {
                kind: ExtractedItemKind::FilePath,
                display: "src/main.rs:42".into(),
                target: "/tmp/src/main.rs".into(),
                line: Some(42),
                exists: true,
                context: "error at src/main.rs:42".into(),
            }],
        };
        write_frame(&mut server_stream, &ext_res).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            ext_res
        );

        for action in [
            CommandAction::JoinPane {
                source_tab: TabId::from("t1"),
                source_split: None,
                axis: Axis::Horizontal,
            },
            CommandAction::SendPane {
                target_tab: TabId::from("t2"),
                axis: Axis::Vertical,
            },
            CommandAction::BreakPane,
            CommandAction::MoveTabToWindow {
                tab_id: None,
                target_window: "ops".into(),
                follow: true,
            },
            CommandAction::NextLayout,
            CommandAction::ApplyLayout(LayoutPreset::Tiled),
            CommandAction::FocusLastSplit,
            CommandAction::OpenPathInEditor {
                path: "/tmp/foo.rs".into(),
                line: Some(10),
            },
            CommandAction::ToggleSyncTyping,
        ] {
            let msg = ClientMsg::Action(action);
            write_frame(&mut client_stream, &msg).await.unwrap();
            assert_eq!(
                read_frame::<_, ClientMsg>(&mut server_stream)
                    .await
                    .unwrap()
                    .unwrap(),
                msg
            );
        }

        let gs_req = ClientMsg::GlobalSearch {
            query: "error".into(),
        };
        write_frame(&mut client_stream, &gs_req).await.unwrap();
        assert_eq!(
            read_frame::<_, ClientMsg>(&mut server_stream)
                .await
                .unwrap()
                .unwrap(),
            gs_req
        );

        let gs_res = ServerMsg::GlobalSearchResults {
            query: "error".into(),
            hits: vec![GlobalSearchHit {
                window_id: WindowId::from("w1"),
                window_name: "main".into(),
                tab_id: TabId::from("t2"),
                tab_index: 2,
                tab_title: "build".into(),
                split_id: SplitId::from("s3"),
                split_index: 1,
                split_count: 2,
                is_current_window: true,
                row: 4,
                start_col: 0,
                end_col: 5,
                preview: "error: build failed".into(),
                matched_text: "error".into(),
            }],
        };
        write_frame(&mut server_stream, &gs_res).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            gs_res
        );

        let sync_snap = ServerMsg::StatusDump(Box::new(UiSnapshot {
            window_id: WindowId::from("w1"),
            window_name: "main".into(),
            windows: Vec::new(),
            active_tab: TabId::from("t1"),
            tabs: Vec::new(),
            focused_split: SplitId::from("s1"),
            zoomed: false,
            sync_typing: true,
            splits: Vec::new(),
            borders: Vec::new(),
            focused_ssh: None,
            archive_count: 0,
            archived_tabs: Vec::new(),
            favorites: Vec::new(),
            ssh_hosts: Vec::new(),
            recent_tabs: Vec::new(),
        }));
        write_frame(&mut server_stream, &sync_snap).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            sync_snap
        );

        let ack = ServerMsg::ActionAck {
            ok: false,
            error: Some("window not found".into()),
        };
        write_frame(&mut server_stream, &ack).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            ack
        );

        let mismatch = ServerMsg::VersionMismatch {
            server_version: PROTOCOL_VERSION,
            client_version: 99,
        };
        write_frame(&mut server_stream, &mismatch).await.unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut client_stream)
                .await
                .unwrap()
                .unwrap(),
            mismatch
        );

        drop(client_stream);
        let eof: Option<ClientMsg> = read_frame(&mut server_stream).await.unwrap();
        assert!(eof.is_none());
    }

    #[tokio::test]
    async fn rejects_truncated_header_truncated_payload_oversized_and_trailing_bytes() {
        // 1. Truncated 2-byte header must error, NOT return Ok(None)
        let mut partial_hdr: &[u8] = &[0x05, 0x00];
        let err = read_frame::<_, ClientMsg>(&mut partial_hdr)
            .await
            .unwrap_err();
        assert!(matches!(err, FrameError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof));

        // 2. Oversized header rejected immediately
        let big_len = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes();
        let mut big_slice: &[u8] = &big_len;
        let err = read_frame::<_, ClientMsg>(&mut big_slice)
            .await
            .unwrap_err();
        assert!(matches!(err, FrameError::TooLarge(_)));

        // 3. Truncated payload claiming 10 MiB but only 3 bytes available errors without pre-allocating 10 MiB
        let mut trunc_buf = Vec::new();
        trunc_buf.extend_from_slice(&(10u32 * 1024 * 1024).to_le_bytes());
        trunc_buf.extend_from_slice(&[1, 2, 3]);
        let mut trunc_slice: &[u8] = &trunc_buf;
        let err = read_frame::<_, ClientMsg>(&mut trunc_slice)
            .await
            .unwrap_err();
        assert!(matches!(err, FrameError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof));

        // 4. Trailing unread bytes rejected
        let mut payload = postcard::to_allocvec(&ClientMsg::Detach).unwrap();
        payload.extend_from_slice(&[0xDE, 0xAD]);
        let mut framed = Vec::new();
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(&payload);
        let mut framed_slice: &[u8] = &framed;
        let err = read_frame::<_, ClientMsg>(&mut framed_slice)
            .await
            .unwrap_err();
        assert!(matches!(err, FrameError::TrailingBytes(2)));
    }
}
