//! Length-prefixed postcard framing: `u32` little-endian length followed by the payload.

use std::io::{self, Read, Write};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Event, Response, ServerMessage};

/// Upper bound for a single message; guards against garbage on the socket.
pub const MAX_MESSAGE: usize = 256 * 1024 * 1024;

/// Events of at least this many bytes are deflated for a client that asked for it
/// ([`crate::CAP_DEFLATE`]): smaller ones don't pay for the compressor.
pub const DEFLATE_MIN: usize = 1024;

/// Lower threshold for [`crate::CAP_DEFLATE_V2`] clients (`512 B` for events and responses).
pub const DEFLATE_V2_MIN: usize = 512;

/// The most a compressed event may inflate to, and the largest event deflated (a bigger one goes
/// plain). Output is at most a parse slice (256 KiB, see the daemon's `PARSE_SLICE`) and a
/// replay (`Attach`) is a pane's screen and scrollback, which is larger only with a big
/// scrollback; that goes plain. A peer's compressed frame can be a few KiB and inflate to
/// 1000 times that, so the bound keeps a client from allocating more than this per frame.
pub const MAX_INFLATED: usize = 8 * 1024 * 1024;

/// Maximum inflated payload for [`Response::Compressed`] (`64 MiB`), covering `CLIP_MAX`
/// clipboard responses, diffs, and transcripts while still defending against zip bombs.
pub const MAX_INFLATED_RESPONSE: usize = 64 * 1024 * 1024;

/// Raw chunk size when splitting a large [`Event::Attach`] into [`Event::AttachChunk`]s for
/// [`crate::CAP_DEFLATE_V2`] clients, keeping every chunk well under [`MAX_INFLATED`].
pub const ATTACH_CHUNK_SIZE: usize = 4 * 1024 * 1024;

/// Client-side ceiling for reassembling [`Event::AttachChunk`] sequences.
pub const MAX_ATTACH_BYTES: usize = 64 * 1024 * 1024;

/// Compression mode negotiated with a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeflateMode {
    Off,
    V1,
    V2,
}

pub fn encode<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let payload =
        postcard::to_stdvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(frame(&payload))
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// The frame for `msg` to a client that does (`deflate`) or doesn't have [`crate::CAP_DEFLATE`].
/// An event of at least [`DEFLATE_MIN`] bytes and at most [`MAX_INFLATED`] goes as an
/// [`Event::Compressed`] when that is smaller; anything else goes as [`encode`] would send it.
pub fn encode_frame(msg: &ServerMessage, deflate: bool) -> io::Result<Vec<u8>> {
    encode_frame_mode(
        msg,
        if deflate {
            DeflateMode::V1
        } else {
            DeflateMode::Off
        },
    )
}

/// Encodes `msg` according to `mode`:
/// - `Off`: plain postcard frame.
/// - `V1` ([`crate::CAP_DEFLATE`]): deflates `ServerMessage::Event` in `DEFLATE_MIN..=MAX_INFLATED`.
/// - `V2` ([`crate::CAP_DEFLATE_V2`]): deflates `Event` in `DEFLATE_V2_MIN..=MAX_INFLATED`, and
///   deflates `Ok(Response)` in `DEFLATE_V2_MIN..=MAX_INFLATED_RESPONSE` as
///   [`Response::Compressed`] while keeping the outer `Response` tag and `id` plaintext.
pub fn encode_frame_mode(msg: &ServerMessage, mode: DeflateMode) -> io::Result<Vec<u8>> {
    let payload =
        postcard::to_stdvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    match mode {
        DeflateMode::Off => Ok(frame(&payload)),
        DeflateMode::V1 => {
            if matches!(msg, ServerMessage::Event(_))
                && (DEFLATE_MIN..=MAX_INFLATED).contains(&payload.len())
            {
                let data = deflated(&payload)?;
                if data.len() < payload.len() {
                    return encode(&ServerMessage::Event(Event::Compressed { data }));
                }
            }
            Ok(frame(&payload))
        }
        DeflateMode::V2 => match msg {
            ServerMessage::Event(_)
                if (DEFLATE_V2_MIN..=MAX_INFLATED).contains(&payload.len()) =>
            {
                let data = deflated(&payload)?;
                if data.len() < payload.len() {
                    return encode(&ServerMessage::Event(Event::Compressed { data }));
                }
                Ok(frame(&payload))
            }
            ServerMessage::Response {
                id,
                result: Ok(resp),
            } => {
                let resp_bytes = postcard::to_stdvec(resp)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if (DEFLATE_V2_MIN..=MAX_INFLATED_RESPONSE).contains(&resp_bytes.len()) {
                    let data = deflated(&resp_bytes)?;
                    if data.len() < resp_bytes.len() {
                        return encode(&ServerMessage::Response {
                            id: *id,
                            result: Ok(Response::Compressed { data }),
                        });
                    }
                }
                Ok(frame(&payload))
            }
            _ => Ok(frame(&payload)),
        },
    }
}

/// Decodes a message frame, unwrapping [`Event::Compressed`] and [`Response::Compressed`]. Fails
/// on a frame this build can't read, on nested compressed envelopes, and on payloads that inflate
/// past their bounds ([`MAX_INFLATED`] / [`MAX_INFLATED_RESPONSE`]).
pub fn decode_message(frame: &[u8]) -> io::Result<ServerMessage> {
    let msg: ServerMessage = decode(frame)?;
    match msg {
        ServerMessage::Event(Event::Compressed { data }) => {
            let inner: ServerMessage = decode(&inflated(&data, MAX_INFLATED)?)?;
            match inner {
                ServerMessage::Event(ev) if !matches!(ev, Event::Compressed { .. }) => {
                    Ok(ServerMessage::Event(ev))
                }
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "compressed event must contain a non-compressed event",
                )),
            }
        }
        ServerMessage::Response {
            id,
            result: Ok(Response::Compressed { data }),
        } => {
            let inner: Response = decode(&inflated(&data, MAX_INFLATED_RESPONSE)?)?;
            if matches!(inner, Response::Compressed { .. }) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "compressed response inside a compressed one",
                ));
            }
            Ok(ServerMessage::Response {
                id,
                result: Ok(inner),
            })
        }
        other => Ok(other),
    }
}

fn deflated(payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut enc = DeflateEncoder::new(Vec::with_capacity(payload.len() / 2), Compression::fast());
    enc.write_all(payload)?;
    enc.finish()
}

/// Inflates raw deflate `data`; fails when it comes to more than `limit` bytes.
fn inflated(data: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    DeflateDecoder::new(data)
        .take(limit as u64 + 1)
        .read_to_end(&mut out)?;
    if out.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    Ok(out)
}

pub fn write_message<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let buf = encode(msg)?;
    w.write_all(&buf)?;
    w.flush()
}

/// Reads a length-checked message payload incrementally without pre-allocating up to
/// [`MAX_MESSAGE`] up front from an untrusted 4-byte length prefix.
pub fn read_payload<R: Read>(r: &mut R, len: usize) -> io::Result<Vec<u8>> {
    if len > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    r.by_ref().take(len as u64).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        ));
    }
    Ok(buf)
}

/// Read one message's bytes (without decoding). `Ok(None)` on a clean EOF at a boundary.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    read_payload(r, len).map(Some)
}

/// Decodes a message read with [`read_frame`].
pub fn decode<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    postcard::from_bytes(frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The request id at the start of an `Envelope` frame whose request didn't decode (a request
/// of a newer protocol), so it can be answered with an error.
pub fn envelope_id(frame: &[u8]) -> Option<u64> {
    postcard::take_from_bytes::<u64>(frame)
        .ok()
        .map(|(id, _)| id)
}

/// The request id of a `ServerMessage::Response` frame whose result didn't decode (a response
/// of a newer protocol), so the request waiting for it can be failed.
pub fn response_id(frame: &[u8]) -> Option<u64> {
    // Variant 0 is `Response`, whose first field is the id.
    let (variant, rest) = postcard::take_from_bytes::<u32>(frame).ok()?;
    if variant != 0 {
        return None;
    }
    postcard::take_from_bytes::<u64>(rest)
        .ok()
        .map(|(id, _)| id)
}

/// Read one message. Returns `Ok(None)` on a clean EOF at a message boundary.
pub fn read_message<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>> {
    let Some(frame) = read_frame(r)? else {
        return Ok(None);
    };
    decode(&frame).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    // Frozen wire layouts from before Insert Path. Tuples keep the old field order and
    // enum tags independent of the current protocol types.
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct LegacyCompletions {
        word: String,
        items: Vec<(String, u32, Option<String>)>,
    }

    #[test]
    fn insert_path_keeps_old_completion_frames_in_both_directions() {
        let old_request = (7u64, 35u32, 3u64);
        let old_frame = encode(&old_request).unwrap();
        let current: Envelope = read_message(&mut old_frame.as_slice()).unwrap().unwrap();
        assert_eq!(current.id, 7);
        assert!(matches!(current.request, Request::Complete { pane: 3 }));
        let new_frame = encode(&current).unwrap();
        assert_eq!(old_frame, new_frame);
        let (old_again, rest) =
            postcard::take_from_bytes::<(u64, u32, u64)>(payload(&new_frame)).unwrap();
        assert_eq!(old_again, old_request);
        assert!(rest.is_empty());

        let old_response = (
            0u32,
            7u64,
            Ok::<_, String>((
                11u32,
                LegacyCompletions {
                    word: "folder/".into(),
                    items: vec![("folder/a 'quote\"/".into(), 5, Some("directory".into()))],
                },
            )),
        );
        let old_frame = encode(&old_response).unwrap();
        let current = decode_message(payload(&old_frame)).unwrap();
        assert!(
            matches!(&current, ServerMessage::Response { id: 7, result: Ok(Response::Completions(c)) }
            if c.word == "folder/" && c.items.len() == 1 && c.items[0].kind == CompletionKind::Directory)
        );
        let new_frame = encode(&current).unwrap();
        assert_eq!(old_frame, new_frame);
        type OldResponse = (u32, u64, Result<(u32, LegacyCompletions), String>);
        let (old_again, rest) =
            postcard::take_from_bytes::<OldResponse>(payload(&new_frame)).unwrap();
        assert_eq!(old_again, old_response);
        assert!(rest.is_empty());
    }

    #[test]
    fn path_search_uses_new_tags_and_round_trips() {
        let request = Envelope {
            id: 9,
            request: Request::SearchPaths {
                pane: 3,
                query: "../a b".into(),
            },
        };
        let frame = encode(&request).unwrap();
        assert_eq!(&payload(&frame)[..3], &[9, 68, 3]);
        let back: Envelope = read_message(&mut frame.as_slice()).unwrap().unwrap();
        assert!(
            matches!(back.request, Request::SearchPaths { pane: 3, query } if query == "../a b")
        );
        let matches = PathMatches {
            cwd: "/remote/work".into(),
            items: vec![CompletionItem {
                text: "../a b/".into(),
                kind: CompletionKind::Directory,
                description: None,
            }],
            truncated: true,
        };
        let response = ServerMessage::Response {
            id: 9,
            result: Ok(Response::PathMatches(matches.clone())),
        };
        let frame = encode(&response).unwrap();
        assert_eq!(&payload(&frame)[..4], &[0, 9, 0, 21]);
        assert!(
            matches!(decode_message(payload(&frame)).unwrap(), ServerMessage::Response {
            id: 9, result: Ok(Response::PathMatches(back))
        } if back == matches)
        );
    }

    #[test]
    fn roundtrip_request_and_frame() {
        let env = Envelope {
            id: 7,
            request: Request::Key {
                pane: 3,
                key: KeyEvent {
                    key: Key::Named(NamedKey::F(5)),
                    mods: mods::CTRL | mods::SHIFT,
                    action: KeyAction::Press,
                    text: String::new(),
                    shifted: None,
                    base_layout: None,
                },
            },
        };
        let bytes = encode(&env).unwrap();
        let back: Envelope = read_message(&mut &bytes[..]).unwrap().unwrap();
        assert_eq!(back.id, 7);
        assert!(matches!(back.request, Request::Key { pane: 3, .. }));

        let out = ServerMessage::Event(Event::Output {
            pane: 1,
            data: "e\u{301}\x1b[m".as_bytes().to_vec(),
        });
        let bytes = encode(&out).unwrap();
        let back: ServerMessage = read_message(&mut &bytes[..]).unwrap().unwrap();
        match back {
            ServerMessage::Event(Event::Output { pane: 1, data }) => {
                assert_eq!(data, "e\u{301}\x1b[m".as_bytes());
            }
            _ => panic!(),
        }
    }

    /// A notification without a sound of its own (a finished command, a program's OSC 9)
    /// decodes, as it does from an older daemon's `Some`.
    #[test]
    fn notify_roundtrips_with_and_without_a_sound() {
        for sound in [None, Some("Glass".to_owned())] {
            let out = ServerMessage::Event(Event::Notify {
                pane: 2,
                title: "make finished".into(),
                body: "after 20s".into(),
                permission: None,
                sound: sound.clone(),
            });
            let bytes = encode(&out).unwrap();
            let back: ServerMessage = read_message(&mut &bytes[..]).unwrap().unwrap();
            match back {
                ServerMessage::Event(Event::Notify {
                    pane: 2, sound: s, ..
                }) => assert_eq!(s, sound),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn eof_is_none() {
        let empty: &[u8] = &[];
        let r: Option<Envelope> = read_message(&mut &empty[..]).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn unknown_requests_keep_their_id() {
        // An Envelope whose request variant this build doesn't have: id 7, variant 999.
        let mut frame = Vec::new();
        frame.extend_from_slice(&postcard::to_stdvec(&7u64).unwrap());
        frame.extend_from_slice(&postcard::to_stdvec(&999u32).unwrap());
        assert!(decode::<crate::Envelope>(&frame).is_err());
        assert_eq!(envelope_id(&frame), Some(7));
        let mut buf = (frame.len() as u32).to_le_bytes().to_vec();
        buf.extend_from_slice(&frame);
        assert_eq!(read_frame(&mut buf.as_slice()).unwrap(), Some(frame));
    }

    #[test]
    fn unknown_responses_keep_their_id() {
        let known = crate::ServerMessage::Response {
            id: 42,
            result: Ok(crate::Response::Ok),
        };
        let frame = postcard::to_stdvec(&known).unwrap();
        assert_eq!(response_id(&frame), Some(42));
        // Variant 0 (Response), id 9, then a result this build can't decode.
        assert_eq!(response_id(&[0, 9, 0, 0xE7, 0x07]), Some(9));
        let event = crate::ServerMessage::Event(crate::Event::Bell { pane: 1 });
        assert_eq!(response_id(&postcard::to_stdvec(&event).unwrap()), None);
    }

    #[test]
    fn protocol_18_daemons_without_pane_program_are_refused() {
        let ours: Vec<String> = CAPABILITIES.iter().map(|c| (*c).to_owned()).collect();
        assert!(hello_compatible(PROTOCOL_VERSION, &ours));
        let before = ["hello-capabilities", "temp-file", "remote-layout"].map(String::from);
        assert!(!hello_compatible(18, &before));
        assert!(!hello_compatible(17, &ours));
    }

    fn output(len: usize) -> ServerMessage {
        // Terminal output: repetitive, so it deflates.
        ServerMessage::Event(Event::Output {
            pane: 4,
            data: b"\x1b[32mok\x1b[0m line of output\r\n"
                .iter()
                .copied()
                .cycle()
                .take(len)
                .collect(),
        })
    }

    fn payload(frame: &[u8]) -> &[u8] {
        &frame[4..]
    }

    #[test]
    fn deflated_events_round_trip_through_decode_message() {
        let attach = ServerMessage::Event(Event::Attach {
            pane: 4,
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            state: b"\x1b[H".repeat(4096),
        });
        for msg in [attach, output(64 * 1024)] {
            let frame = encode_frame(&msg, true).unwrap();
            let plain = encode_frame(&msg, false).unwrap();
            assert!(frame.len() < plain.len());
            assert!(matches!(
                decode::<ServerMessage>(payload(&frame)),
                Ok(ServerMessage::Event(Event::Compressed { .. }))
            ));
            let back = decode_message(payload(&frame)).unwrap();
            let expect = decode_message(payload(&plain)).unwrap();
            assert_eq!(
                postcard::to_stdvec(&back).unwrap(),
                postcard::to_stdvec(&expect).unwrap()
            );
        }
    }

    #[test]
    fn small_responses_and_clients_without_the_capability_get_plain_frames() {
        let response = ServerMessage::Response {
            id: 3,
            result: Ok(Response::Ok),
        };
        for msg in [output(DEFLATE_MIN - 100), response, output(64 * 1024)] {
            assert_eq!(encode_frame(&msg, false).unwrap(), encode(&msg).unwrap());
        }
        assert_eq!(
            encode_frame(&output(DEFLATE_MIN - 100), true).unwrap(),
            encode(&output(DEFLATE_MIN - 100)).unwrap(),
        );
    }

    #[test]
    fn a_compressed_event_inside_a_compressed_one_is_rejected() {
        let inner = payload(&encode_frame(&output(8192), true).unwrap()).to_vec();
        assert!(matches!(
            decode::<ServerMessage>(&inner),
            Ok(ServerMessage::Event(Event::Compressed { .. }))
        ));
        let nested = encode(&ServerMessage::Event(Event::Compressed {
            data: deflated(&inner).unwrap(),
        }))
        .unwrap();
        assert!(decode_message(payload(&nested)).is_err());
    }

    #[test]
    fn an_oversized_inflation_is_rejected() {
        let data = deflated(&vec![0u8; 64 * 1024]).unwrap();
        assert!(inflated(&data, 1024).is_err());
        assert_eq!(inflated(&data, 64 * 1024).unwrap().len(), 64 * 1024);
    }

    /// A small frame that inflates past the bound is refused, before a client holds it all.
    #[test]
    fn a_deflate_bomb_is_refused() {
        let bomb = deflated(&vec![0u8; MAX_INFLATED + 1]).unwrap();
        assert!(bomb.len() < 64 * 1024, "{}", bomb.len());
        let frame = encode(&ServerMessage::Event(Event::Compressed { data: bomb })).unwrap();
        assert!(decode_message(payload(&frame)).is_err());
    }

    const SCROLLBACK: &[u8] = b"\x1b[32mscrollback line\r\n";

    /// A big replay still round-trips: the daemon deflates it up to the bound.
    #[test]
    fn a_large_attach_round_trips_compressed() {
        let attach = ServerMessage::Event(Event::Attach {
            pane: 4,
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            state: SCROLLBACK.repeat((MAX_INFLATED - 1024) / SCROLLBACK.len()),
        });
        let frame = encode_frame(&attach, true).unwrap();
        assert!(matches!(
            decode::<ServerMessage>(payload(&frame)),
            Ok(ServerMessage::Event(Event::Compressed { .. }))
        ));
        let back = decode_message(payload(&frame)).unwrap();
        assert_eq!(
            postcard::to_stdvec(&back).unwrap(),
            postcard::to_stdvec(&attach).unwrap()
        );
    }

    /// An event past the bound goes plain, so the receiver never refuses a legitimate one.
    #[test]
    fn an_event_past_the_bound_is_sent_plain() {
        let attach = ServerMessage::Event(Event::Attach {
            pane: 4,
            size: PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            state: SCROLLBACK.repeat(MAX_INFLATED / SCROLLBACK.len() + 1),
        });
        let frame = encode_frame(&attach, true).unwrap();
        assert_eq!(frame, encode(&attach).unwrap());
    }

    #[test]
    fn placed_floats_leave_older_ui_commands_as_they_were() {
        // An older app decodes `OpenFloating` by its variant index: the new commands come after it.
        let open = UiCommand::OpenFloating {
            pane: 5,
            target: None,
            background: false,
        };
        assert_eq!(postcard::to_allocvec(&open).unwrap(), [14, 5, 0, 0]);

        let place = UiCommand::PlaceFloating {
            pane: 5,
            place: FloatPlace::Cells {
                anchor: 2,
                col: -1,
                row: 3,
                cols: 40,
                rows: 10,
            },
        };
        let bytes = postcard::to_allocvec(&place).unwrap();
        assert_eq!(bytes[0], 16);
        assert_eq!(postcard::from_bytes::<UiCommand>(&bytes).unwrap(), place);
        // The app reads UI commands as JSON.
        assert_eq!(
            serde_json::to_string(&place).unwrap(),
            r#"{"PlaceFloating":{"pane":5,"place":{"Cells":{"anchor":2,"col":-1,"row":3,"cols":40,"rows":10}}}}"#
        );
    }

    #[test]
    fn minimized_floats_come_after_the_older_ui_commands() {
        let open = UiCommand::OpenFloatingMinimized {
            pane: 5,
            target: Some(2),
            place: None,
        };
        let bytes = postcard::to_allocvec(&open).unwrap();
        assert_eq!(bytes[0], 17);
        assert_eq!(postcard::from_bytes::<UiCommand>(&bytes).unwrap(), open);
        let minimize = UiCommand::MinimizeFloating {
            pane: 5,
            minimized: true,
            place: None,
        };
        assert_eq!(postcard::to_allocvec(&minimize).unwrap(), [18, 5, 1, 0]);
        // The app reads UI commands as JSON.
        assert_eq!(
            serde_json::to_string(&open).unwrap(),
            r#"{"OpenFloatingMinimized":{"pane":5,"target":2,"place":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&minimize).unwrap(),
            r#"{"MinimizeFloating":{"pane":5,"minimized":true,"place":null}}"#
        );
    }

    #[test]
    fn read_payload_validates_bounds_exact_and_short_streams() {
        assert_eq!(read_payload(&mut &b""[..], 0).unwrap(), Vec::<u8>::new());

        let big_payload = vec![b'a'; 100 * 1024];
        assert_eq!(
            read_payload(&mut big_payload.as_slice(), big_payload.len()).unwrap(),
            big_payload
        );

        let err = read_payload(&mut &b"abc"[..], 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let err = read_payload(&mut &b""[..], MAX_MESSAGE + 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversized_header_with_eof_fails_without_preallocation() {
        struct RecordingReader<'a> {
            inner: &'a [u8],
            max_buf_len: usize,
        }

        impl<'a> RecordingReader<'a> {
            fn new(inner: &'a [u8]) -> Self {
                Self {
                    inner,
                    max_buf_len: 0,
                }
            }
        }

        impl Read for RecordingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.max_buf_len = self.max_buf_len.max(buf.len());
                self.inner.read(buf)
            }
        }

        const OVERSIZED_LEN: usize = 200 * 1024 * 1024;
        let len_200_mib = (OVERSIZED_LEN as u32).to_le_bytes();
        let mut with_tail = len_200_mib.to_vec();
        with_tail.extend_from_slice(b"partial-bytes");

        for _ in 0..64 {
            let mut r = RecordingReader::new(b"");
            let err = read_payload(&mut r, OVERSIZED_LEN).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);

            let mut r = RecordingReader::new(&len_200_mib[..]);
            let err = read_frame(&mut r).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);

            let mut r = RecordingReader::new(&len_200_mib[..]);
            let err = read_message::<_, Envelope>(&mut r).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);

            let mut r = RecordingReader::new(&with_tail[..]);
            let err = read_frame(&mut r).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);

            let mut r = RecordingReader::new(&with_tail[..]);
            let err = read_message::<_, Envelope>(&mut r).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            assert!(r.max_buf_len > 0 && r.max_buf_len <= 64 * 1024);
        }
    }

    #[test]
    fn deflate_v2_compresses_512b_events_and_large_responses() {
        let medium_out = output(700);
        // V1 keeps < 1024 B events plain; V2 compresses >= 512 B events.
        assert_eq!(
            encode_frame_mode(&medium_out, DeflateMode::V1).unwrap(),
            encode(&medium_out).unwrap()
        );
        let v2_event = encode_frame_mode(&medium_out, DeflateMode::V2).unwrap();
        assert!(matches!(
            decode::<ServerMessage>(payload(&v2_event)),
            Ok(ServerMessage::Event(Event::Compressed { .. }))
        ));
        assert!(matches!(
            decode_message(payload(&v2_event)).unwrap(),
            ServerMessage::Event(Event::Output { pane: 4, .. })
        ));

        // Large Response compresses under V2, stays plain under V1/Off.
        let large_text = ServerMessage::Response {
            id: 19,
            result: Ok(Response::Text("repeatable line\n".repeat(128))),
        };
        assert_eq!(
            encode_frame_mode(&large_text, DeflateMode::V1).unwrap(),
            encode(&large_text).unwrap()
        );
        let v2_resp = encode_frame_mode(&large_text, DeflateMode::V2).unwrap();
        assert!(v2_resp.len() < encode(&large_text).unwrap().len());
        assert!(matches!(
            decode::<ServerMessage>(payload(&v2_resp)),
            Ok(ServerMessage::Response {
                id: 19,
                result: Ok(Response::Compressed { .. }),
            })
        ));
        match decode_message(payload(&v2_resp)).unwrap() {
            ServerMessage::Response {
                id: 19,
                result: Ok(Response::Text(t)),
            } => assert_eq!(t, "repeatable line\n".repeat(128)),
            other => panic!("unexpected: {other:?}"),
        }

        // Small responses and Err responses stay plain even under V2.
        let small_resp = ServerMessage::Response {
            id: 20,
            result: Ok(Response::Text("short".into())),
        };
        assert_eq!(
            encode_frame_mode(&small_resp, DeflateMode::V2).unwrap(),
            encode(&small_resp).unwrap()
        );
        let err_resp = ServerMessage::Response {
            id: 21,
            result: Err("error ".repeat(200)),
        };
        assert_eq!(
            encode_frame_mode(&err_resp, DeflateMode::V2).unwrap(),
            encode(&err_resp).unwrap()
        );
    }

    #[test]
    fn response_compressed_preserves_plaintext_response_id() {
        let large_resp = ServerMessage::Response {
            id: 777,
            result: Ok(Response::Text("abc123 ".repeat(300))),
        };
        let frame = encode_frame_mode(&large_resp, DeflateMode::V2).unwrap();
        assert_eq!(response_id(payload(&frame)), Some(777));

        // Even with corrupt inner compressed payload, outer id remains readable.
        let corrupt = encode(&ServerMessage::Response {
            id: 888,
            result: Ok(Response::Compressed {
                data: vec![0xff, 0x00, 0xab],
            }),
        })
        .unwrap();
        assert_eq!(response_id(payload(&corrupt)), Some(888));
        assert!(decode_message(payload(&corrupt)).is_err());
    }

    #[test]
    fn nested_compressed_response_and_response_bomb_rejected() {
        let inner = Response::Compressed {
            data: deflated(&postcard::to_stdvec(&Response::Ok).unwrap()).unwrap(),
        };
        let nested = encode(&ServerMessage::Response {
            id: 5,
            result: Ok(Response::Compressed {
                data: deflated(&postcard::to_stdvec(&inner).unwrap()).unwrap(),
            }),
        })
        .unwrap();
        assert!(decode_message(payload(&nested)).is_err());

        // > MAX_INFLATED_RESPONSE bomb is rejected without full allocation.
        let bomb = deflated(&vec![b'x'; MAX_INFLATED_RESPONSE + 1]).unwrap();
        let frame = encode(&ServerMessage::Response {
            id: 6,
            result: Ok(Response::Compressed { data: bomb }),
        })
        .unwrap();
        assert!(decode_message(payload(&frame)).is_err());
    }

    #[test]
    fn attach_chunk_postcard_indices_are_additive() {
        // Existing variant indices remain unchanged; new variants are at tail indices 31 and 24.
        let agent_stream_resp = Response::AgentStream(AgentStreamSnapshot {
            pane: 1,
            ..Default::default()
        });
        assert_eq!(postcard::to_stdvec(&agent_stream_resp).unwrap()[0], 30);

        let compressed_resp = Response::Compressed { data: vec![1, 2] };
        assert_eq!(postcard::to_stdvec(&compressed_resp).unwrap()[0], 31);

        let agent_stream_ev = Event::AgentStream(AgentStreamDelta {
            pane: 1,
            ..Default::default()
        });
        assert_eq!(postcard::to_stdvec(&agent_stream_ev).unwrap()[0], 23);

        let attach_chunk_ev = Event::AttachChunk {
            pane: 1,
            size: PaneSize::default(),
            seq: 0,
            total: 2,
            data: vec![3, 4],
        };
        assert_eq!(postcard::to_stdvec(&attach_chunk_ev).unwrap()[0], 24);
    }

    #[test]
    fn compressed_event_rejects_smuggled_response() {
        let smuggled_plain = encode(&ServerMessage::Event(Event::Compressed {
            data: deflated(
                &postcard::to_stdvec(&ServerMessage::Response {
                    id: 99,
                    result: Ok(Response::Ok),
                })
                .unwrap(),
            )
            .unwrap(),
        }))
        .unwrap();
        let err = decode_message(payload(&smuggled_plain)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let smuggled_compressed = encode(&ServerMessage::Event(Event::Compressed {
            data: deflated(
                &postcard::to_stdvec(&ServerMessage::Response {
                    id: 100,
                    result: Ok(Response::Compressed {
                        data: deflated(b"inner").unwrap(),
                    }),
                })
                .unwrap(),
            )
            .unwrap(),
        }))
        .unwrap();
        let err = decode_message(payload(&smuggled_compressed)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn delta_attach_postcard_indices_and_deflate_roundtrip() {
        assert_eq!(CAP_DELTA_ATTACH, "delta-attach");
        assert!(CAPABILITIES.contains(&CAP_DELTA_ATTACH));

        // Frozen existing indices must never drift.
        assert_eq!(
            postcard::to_stdvec(&Event::Attach {
                pane: 1,
                size: PaneSize::default(),
                state: vec![1],
            })
            .unwrap()[0],
            0
        );
        assert_eq!(
            postcard::to_stdvec(&Event::Output {
                pane: 1,
                data: vec![1],
            })
            .unwrap()[0],
            1
        );
        assert_eq!(
            postcard::to_stdvec(&Event::Resized {
                pane: 1,
                size: PaneSize::default(),
            })
            .unwrap()[0],
            2
        );
        assert_eq!(
            postcard::to_stdvec(&Request::Subscribe { pane: 1 }).unwrap()[0],
            13
        );
        assert_eq!(
            postcard::to_stdvec(&Response::Compressed { data: vec![1] }).unwrap()[0],
            31
        );
        assert_eq!(
            postcard::to_stdvec(&Event::AttachChunk {
                pane: 1,
                size: PaneSize::default(),
                seq: 0,
                total: 1,
                data: vec![1],
            })
            .unwrap()[0],
            24
        );

        // New trailing variants: Request::SubscribeSince = 90, Event::AttachDelta = 25.
        let sub_since = Request::SubscribeSince {
            pane: 42,
            since_seq: 9001,
        };
        let sub_bytes = postcard::to_stdvec(&sub_since).unwrap();
        assert_eq!(sub_bytes[0], 90);
        assert!(matches!(
            postcard::from_bytes::<Request>(&sub_bytes).unwrap(),
            Request::SubscribeSince {
                pane: 42,
                since_seq: 9001
            }
        ));

        let delta = Event::AttachDelta {
            pane: 42,
            seq: 9001,
            data: b"hello delta".repeat(200),
        };
        let delta_bytes = postcard::to_stdvec(&delta).unwrap();
        assert_eq!(delta_bytes[0], 25);

        // Empty anchor AttachDelta stays uncompressed even under V2; large delta compresses and roundtrips.
        let anchor = ServerMessage::Event(Event::AttachDelta {
            pane: 42,
            seq: 12345,
            data: Vec::new(),
        });
        assert_eq!(
            encode_frame_mode(&anchor, DeflateMode::V2).unwrap(),
            encode(&anchor).unwrap()
        );
        for mode in [DeflateMode::Off, DeflateMode::V1, DeflateMode::V2] {
            let msg = ServerMessage::Event(delta.clone());
            let frame = encode_frame_mode(&msg, mode).unwrap();
            match decode_message(payload(&frame)).unwrap() {
                ServerMessage::Event(Event::AttachDelta { pane, seq, data }) => {
                    assert_eq!(pane, 42);
                    assert_eq!(seq, 9001);
                    assert_eq!(data, b"hello delta".repeat(200));
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    #[test]
    fn clip_spool_postcard_indices_and_deflate_roundtrip() {
        assert_eq!(CAP_CLIP_SPOOL, "clip-spool");
        assert!(CAPABILITIES.contains(&CAP_CLIP_SPOOL));
        assert_eq!(CAPABILITIES.get(27), Some(&CAP_CLIP_SPOOL));

        // Frozen tail indices from 2B/2C must not shift.
        assert_eq!(
            postcard::to_stdvec(&Request::SubscribeSince {
                pane: 1,
                since_seq: 1
            })
            .unwrap()[0],
            90
        );
        assert_eq!(
            postcard::to_stdvec(&Response::Compressed { data: vec![1] }).unwrap()[0],
            31
        );
        assert_eq!(
            postcard::to_stdvec(&Event::AttachChunk {
                pane: 1,
                size: PaneSize::default(),
                seq: 0,
                total: 1,
                data: vec![1],
            })
            .unwrap()[0],
            24
        );
        assert_eq!(
            postcard::to_stdvec(&Event::AttachDelta {
                pane: 1,
                seq: 1,
                data: Vec::new(),
            })
            .unwrap()[0],
            25
        );

        // New trailing variants: Request::ClipboardReadChunk = 91,
        // Response::ClipboardChunk = 32, Event::ClipboardSpoolReady = 26.
        let req = Request::ClipboardReadChunk {
            pane: 7,
            id: 42,
            offset: 1024,
            max_bytes: CLIP_SPOOL_CHUNK_DEFAULT,
        };
        let req_bytes = postcard::to_stdvec(&req).unwrap();
        assert_eq!(req_bytes[0], 91);
        assert!(matches!(
            postcard::from_bytes::<Request>(&req_bytes).unwrap(),
            Request::ClipboardReadChunk {
                pane: 7,
                id: 42,
                offset: 1024,
                max_bytes: CLIP_SPOOL_CHUNK_DEFAULT,
            }
        ));

        let chunk_payload = b"clipboard-chunk-".repeat(60 * 1024); // 960 KiB
        assert_eq!(chunk_payload.len(), CLIP_SPOOL_CHUNK_MAX as usize);
        let resp = Response::ClipboardChunk {
            data: chunk_payload.clone(),
            eof: false,
        };
        assert_eq!(postcard::to_stdvec(&resp).unwrap()[0], 32);

        for mode in [DeflateMode::Off, DeflateMode::V1, DeflateMode::V2] {
            let msg = ServerMessage::Response {
                id: 123,
                result: Ok(resp.clone()),
            };
            let frame = encode_frame_mode(&msg, mode).unwrap();
            assert_eq!(response_id(payload(&frame)), Some(123));
            match decode_message(payload(&frame)).unwrap() {
                ServerMessage::Response {
                    id: 123,
                    result: Ok(Response::ClipboardChunk { data, eof }),
                } => {
                    assert_eq!(data, chunk_payload);
                    assert!(!eof);
                }
                other => panic!("unexpected response in {mode:?}: {other:?}"),
            }
        }

        let inline_ev = Event::ClipboardSpoolReady {
            pane: 7,
            id: 0,
            bytes: CLIP_SPOOL_INLINE_MAX as u64,
            inline: Some("a".repeat(CLIP_SPOOL_INLINE_MAX)),
        };
        assert_eq!(postcard::to_stdvec(&inline_ev).unwrap()[0], 26);

        let blob_ev = Event::ClipboardSpoolReady {
            pane: 7,
            id: 99,
            bytes: 1_000_000,
            inline: None,
        };
        assert_eq!(postcard::to_stdvec(&blob_ev).unwrap()[0], 26);

        for ev in [inline_ev, blob_ev] {
            for mode in [DeflateMode::Off, DeflateMode::V1, DeflateMode::V2] {
                let msg = ServerMessage::Event(ev.clone());
                let frame = encode_frame_mode(&msg, mode).unwrap();
                match (decode_message(payload(&frame)).unwrap(), &ev) {
                    (
                        ServerMessage::Event(Event::ClipboardSpoolReady {
                            pane: gp,
                            id: gi,
                            bytes: gb,
                            inline: g_in,
                        }),
                        Event::ClipboardSpoolReady {
                            pane: ep,
                            id: ei,
                            bytes: eb,
                            inline: e_in,
                        },
                    ) => {
                        assert_eq!((gp, gi, gb, g_in), (*ep, *ei, *eb, e_in.clone()));
                    }
                    other => panic!("unexpected event in {mode:?}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn push_rules_and_start_capabilities_and_index() {
        assert_eq!(CAP_PUSH_RULES, "push-rules");
        assert_eq!(CAP_PUSH_START, "push-start");
        assert_eq!(CAPABILITIES.get(27), Some(&CAP_CLIP_SPOOL));
        assert_eq!(CAPABILITIES.get(28), Some(&CAP_PUSH_RULES));
        assert_eq!(CAPABILITIES.get(29), Some(&CAP_PUSH_START));

        // Frozen index 91 remains ClipboardReadChunk; new SetPushRules is 92.
        assert_eq!(
            postcard::to_stdvec(&Request::ClipboardReadChunk {
                pane: 1,
                id: 1,
                offset: 0,
                max_bytes: 0,
            })
            .unwrap()[0],
            91
        );

        let default_rules = PushRules::default();
        assert_eq!(
            default_rules,
            PushRules {
                enabled: true,
                permission: true,
                needs_input: true,
                done: true,
                error: true,
                push_to_start: false,
            }
        );
        assert_eq!(
            serde_json::from_str::<PushRules>("{}").unwrap(),
            default_rules
        );
        assert_eq!(
            serde_json::from_str::<PushRules>(r#"{"done":false,"push_to_start":true}"#).unwrap(),
            PushRules {
                done: false,
                push_to_start: true,
                ..default_rules.clone()
            }
        );

        let custom = PushRules {
            enabled: true,
            permission: true,
            needs_input: false,
            done: false,
            error: true,
            push_to_start: true,
        };
        let req = Request::SetPushRules {
            device: "dev-1".into(),
            rules: custom.clone(),
        };
        let bytes = postcard::to_stdvec(&req).unwrap();
        assert_eq!(bytes[0], 92);
        match postcard::from_bytes::<Request>(&bytes).unwrap() {
            Request::SetPushRules { device, rules } => {
                assert_eq!(device, "dev-1");
                assert_eq!(rules, custom);
            }
            other => panic!("unexpected postcard request: {other:?}"),
        }

        let json = serde_json::to_string(&req).unwrap();
        match serde_json::from_str::<Request>(&json).unwrap() {
            Request::SetPushRules { device, rules } => {
                assert_eq!(device, "dev-1");
                assert_eq!(rules, custom);
            }
            other => panic!("unexpected json request: {other:?}"),
        }

        let env = Envelope {
            id: 77,
            request: req,
        };
        let frame = encode(&env).unwrap();
        match decode::<Envelope>(payload(&frame)).unwrap() {
            Envelope {
                id: 77,
                request: Request::SetPushRules { device, rules },
            } => {
                assert_eq!(device, "dev-1");
                assert_eq!(rules, custom);
            }
            other => panic!("unexpected envelope: {other:?}"),
        }
    }

    #[test]
    fn todo_capability_and_roundtrip() {
        assert_eq!(CAP_TODO, "todo");
        assert!(CAPABILITIES.contains(&CAP_TODO));

        let list = TodoList {
            list: TodoListKey::Named("sprint".into()),
            groups: vec![
                TodoGroup {
                    title: "Ship".into(),
                    progress: Some(0.5),
                    items: vec![
                        TodoItem {
                            id: 1,
                            text: "Build daemon".into(),
                            status: TodoStatus::Done,
                        },
                        TodoItem {
                            id: 2,
                            text: "Build UI".into(),
                            status: TodoStatus::Active,
                        },
                    ],
                },
                TodoGroup {
                    title: "Auto".into(),
                    progress: None,
                    items: vec![TodoItem {
                        id: 3,
                        text: "Default auto progress group".into(),
                        status: TodoStatus::Pending,
                    }],
                },
            ],
            next_id: 4,
            rev: 4,
            updated_at_ms: 1_700_000_000_000,
        };

        // Postcard roundtrip of TodoSummary with both None and Some active_text.
        for summary in [
            list.summary(),
            TodoSummary {
                done: 1,
                active: 0,
                total: 1,
                progress: 1.0,
                active_text: None,
            },
        ] {
            let bin = postcard::to_stdvec(&summary).unwrap();
            let got: TodoSummary = postcard::from_bytes(&bin).unwrap();
            assert_eq!(got, summary);
        }

        for req in [
            Request::TodoListAll,
            Request::TodoGet {
                list: TodoListKey::Pane(9),
            },
            Request::TodoSet {
                list: list.list.clone(),
                groups: list.groups.clone(),
                next_id: Some(3),
            },
            Request::TodoMutate {
                list: TodoListKey::Pane(9),
                op: TodoOp::ToggleItem { id: 2 },
            },
            Request::TodoMutate {
                list: TodoListKey::Pane(9),
                op: TodoOp::Next,
            },
            Request::TodoClear {
                list: TodoListKey::Pane(9),
            },
            Request::Ui(UiCommand::TodoInspector {
                pane: Some(9),
                list: Some(TodoListKey::Named("sprint".into())),
                open: Some(true),
            }),
        ] {
            let bin = postcard::to_stdvec(&req).unwrap();
            let _: Request = postcard::from_bytes(&bin).unwrap();
            let json = serde_json::to_string(&req).unwrap();
            let _: Request = serde_json::from_str(&json).unwrap();
        }

        for resp in [
            Response::TodoList(Some(list.clone())),
            Response::TodoLists(vec![list.clone()]),
            Response::TodoMutated {
                list: list.clone(),
                added_id: Some(3),
            },
        ] {
            let msg = ServerMessage::Response {
                id: 1,
                result: Ok(resp),
            };
            let frame = encode(&msg).unwrap();
            let _: ServerMessage = decode(payload(&frame)).unwrap();
        }

        let ev = Event::TodoChanged {
            list: list.list.clone(),
            state: Some(list.clone()),
        };
        let frame = encode(&ServerMessage::Event(ev.clone())).unwrap();
        match decode::<ServerMessage>(payload(&frame)).unwrap() {
            ServerMessage::Event(Event::TodoChanged { list: k, state }) => {
                assert_eq!(k, list.list);
                assert_eq!(state, Some(list));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn agent_media_v2_codec_roundtrips() {
        for req in [
            Request::SubscribeAgentV2 {
                pane: 3,
                limit: Some(80),
            },
            Request::AgentStreamPageV2 {
                pane: 3,
                before_seq: Some(15),
                limit: Some(40),
            },
            Request::ReadAgentMedia {
                pane: 3,
                id: "b".repeat(64),
                offset: 0,
                max_bytes: AGENT_MEDIA_CHUNK_DEFAULT,
            },
        ] {
            let env = Envelope { id: 9, request: req };
            let frame = encode(&env).unwrap();
            let back: Envelope = read_message(&mut frame.as_slice()).unwrap().unwrap();
            assert_eq!(back.id, 9);
            assert_eq!(to_json(&back.request), to_json(&env.request));
        }

        let item = AgentItemV2 {
            seq: 2,
            timestamp_ms: Some(1_700_000_000_000),
            kind: AgentItemKind::Assistant {
                text: "See ![plot](plot.png)".into(),
            },
            attachments: vec![AgentMediaRef::Path {
                id: "c".repeat(64),
                path: "/repo/plot.png".into(),
                cwd: Some("/repo".into()),
                mime: Some("image/png".into()),
                alt: Some("plot".into()),
            }],
        };
        let snap = AgentStreamV2Snapshot {
            pane: 3,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("s1".into()),
            items: vec![item.clone()],
            has_more: true,
            total_items: 12,
        };
        let chunk = AgentMediaChunk {
            mime: "image/png".into(),
            data: [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a].repeat(128),
            total_bytes: 1024,
            eof: true,
        };
        let delta = AgentStreamV2Delta {
            pane: 3,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("s1".into()),
            reset: false,
            items: vec![item],
            has_more: false,
            total_items: 13,
        };

        for msg in [
            ServerMessage::Response {
                id: 1,
                result: Ok(Response::AgentStreamV2(snap.clone())),
            },
            ServerMessage::Response {
                id: 2,
                result: Ok(Response::AgentMediaChunk(chunk.clone())),
            },
            ServerMessage::Event(Event::AgentStreamV2(delta.clone())),
        ] {
            for mode in [DeflateMode::Off, DeflateMode::V1, DeflateMode::V2] {
                let frame = encode_frame_mode(&msg, mode).unwrap();
                let back = decode_message(payload(&frame)).unwrap();
                assert_eq!(to_json(&back), to_json(&msg));
            }
        }
    }
}
