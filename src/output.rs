//! Splits the embedded shell's output into what the vt100 emulator draws and
//! what only the real terminal (Herdr's pane or popup) can handle: queries it
//! answers, such as device attributes and colors, and input modes the
//! emulator does not track, such as the kitty keyboard protocol, focus
//! reports, cursor shape, and clipboard writes. Bells, titles, and desktop
//! notifications pass through too. Replies arrive on stdin and
//! reach the shell with the rest of the input. Queries about the emulated
//! screen itself, such as the cursor position, are answered by the host from
//! the emulator instead, since the real terminal's answer would be wrong.
//!
//! Limitations: those host answers go out at once, so they can reach the
//! shell before replies to queries sent ahead of them, which come back
//! through Herdr; apps that end a probe with a cursor position query rather
//! than device attributes may then miss a feature. Hyperlinks (OSC 8) and
//! inline images (kitty graphics, sixel) are not drawn: the emulator does not
//! support them, and passing them through would attach them to whatever the
//! host draws next.

/// An unterminated sequence longer than this is drawn as text rather than
/// held back further.
const MAX_SEQUENCE: usize = 1 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Piece {
    /// Bytes for the emulator only.
    Text(Vec<u8>),
    /// A sequence for the emulator, with what to send the terminal.
    Forward { emulate: Vec<u8>, send: Vec<u8> },
    /// A query the host answers once the emulator has processed it.
    Query(Query, Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    /// `CSI 6n`.
    CursorPosition,
    /// `CSI ? 6n`.
    ExtendedCursorPosition,
    /// `CSI 5n`.
    Status,
    /// `CSI 18t`.
    TextAreaSize,
}

impl Query {
    /// The reply for an emulated screen with this cursor and size.
    pub fn reply(self, (row, col): (u16, u16), (rows, cols): (u16, u16)) -> Vec<u8> {
        let (row, col) = (row + 1, col + 1);
        match self {
            Self::CursorPosition => format!("\x1b[{row};{col}R"),
            Self::ExtendedCursorPosition => format!("\x1b[?{row};{col};1R"),
            Self::Status => "\x1b[0n".into(),
            Self::TextAreaSize => format!("\x1b[8;{rows};{cols}t"),
        }
        .into_bytes()
    }
}

/// Holds back a sequence cut off at the end of a read until it completes.
#[derive(Default)]
pub struct Scanner {
    carry: Vec<u8>,
}

impl Scanner {
    pub fn feed(&mut self, input: &[u8]) -> Vec<Piece> {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(input);
        let mut pieces = Vec::new();
        let (mut text, mut i) = (0, 0);
        while let Some(offset) = data[i..].iter().position(|&b| b == 0x1b || b == 0x07) {
            let start = i + offset;
            // A bell outside an escape string: forwarded so the terminal
            // still rings or notifies.
            if data[start] == 0x07 {
                push_text(&mut pieces, &data[text..start]);
                pieces.push(Piece::Forward {
                    emulate: b"\x07".to_vec(),
                    send: b"\x07".to_vec(),
                });
                (text, i) = (start + 1, start + 1);
                continue;
            }
            let Some(len) = sequence_len(&data[start..]) else {
                if data.len() - start < MAX_SEQUENCE {
                    push_text(&mut pieces, &data[text..start]);
                    self.carry = data[start..].to_vec();
                    return pieces;
                }
                i = start + 1;
                continue;
            };
            i = start + len;
            if let Some(piece) = classify(&data[start..i]) {
                push_text(&mut pieces, &data[text..start]);
                pieces.push(piece);
                text = i;
            }
        }
        push_text(&mut pieces, &data[text..]);
        pieces
    }
}

fn push_text(pieces: &mut Vec<Piece>, bytes: &[u8]) {
    if !bytes.is_empty() {
        pieces.push(Piece::Text(bytes.to_vec()));
    }
}

/// Length of the escape sequence at the start of `buf`, or `None` when it
/// is cut off.
fn sequence_len(buf: &[u8]) -> Option<usize> {
    match buf.get(1)? {
        b'[' => {
            for (j, &b) in buf.iter().enumerate().skip(2) {
                match b {
                    0x20..=0x3f => {}
                    0x40..=0x7e => return Some(j + 1),
                    // Malformed: end it here, as the emulator does.
                    _ => return Some(j),
                }
            }
            None
        }
        b']' | b'P' | b'_' | b'^' | b'X' => {
            for j in 2..buf.len() {
                match buf[j] {
                    0x07 => return Some(j + 1),
                    0x1b => {
                        return match buf.get(j + 1)? {
                            b'\\' => Some(j + 2),
                            // Another escape aborts the string.
                            _ => Some(j),
                        };
                    }
                    _ => {}
                }
            }
            None
        }
        // Intermediates then a final byte, such as a charset designation.
        // A control byte, such as another ESC, aborts it there instead.
        _ => buf
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, b)| !(0x20..=0x2f).contains(*b))
            .map(|(j, &b)| if b < 0x20 { j } else { j + 1 }),
    }
}

fn classify(seq: &[u8]) -> Option<Piece> {
    let forward = || Piece::Forward {
        emulate: seq.to_vec(),
        send: seq.to_vec(),
    };
    let query = |q| Some(Piece::Query(q, seq.to_vec()));
    match seq {
        [0x1b, b'[', body @ .., last] => match (*last, body) {
            // Kitty keyboard protocol: push, pop, set, and query flags.
            (b'u', [b'>' | b'<' | b'=' | b'?', ..]) => Some(forward()),
            // xterm modifyOtherKeys: set, reset, and query (XTMODKEYS). Herdr
            // encodes keys for the popup the way these ask.
            (b'm', [b'>' | b'?', ..]) | (b'n', [b'>', ..]) => Some(forward()),
            // Device attributes.
            (b'c', _) => Some(forward()),
            // XTVERSION, and DECSCUSR (cursor shape).
            (b'q', [b'>', ..] | [.., b' ']) => Some(forward()),
            // DECRQM: is a mode supported?
            (b'p', [.., b'$']) => Some(forward()),
            (b'n', b"6") => query(Query::CursorPosition),
            (b'n', b"?6") => query(Query::ExtendedCursorPosition),
            (b'n', b"5") => query(Query::Status),
            (b't', b"18") => query(Query::TextAreaSize),
            // Pixel sizes (XTWINOPS 14 and 16), which only the real terminal
            // knows. 14 reports the whole pane or popup, which is larger than
            // the emulated screen.
            (b't', b"14" | b"16") => Some(forward()),
            // Other DSR queries the terminal answers, such as `CSI ? 996 n`
            // (color scheme).
            (b'n', [b'?', ..]) => Some(forward()),
            // Focus reports, which the emulator does not track. Other private
            // modes the host mirrors from the emulator or manages itself.
            (b'h' | b'l', [b'?', modes @ ..]) => modes
                .split(|&b| b == b';')
                .any(|mode| mode == b"1004")
                .then(|| Piece::Forward {
                    emulate: seq.to_vec(),
                    send: format!("\x1b[?1004{}", *last as char).into_bytes(),
                }),
            _ => None,
        },
        [0x1b, b']', body @ ..] => {
            let body = body
                .strip_suffix(b"\x07")
                .or_else(|| body.strip_suffix(b"\x1b\\"))
                .unwrap_or(body);
            // Clipboard writes, and color queries (`OSC 11;?`).
            let color_query = [&b"4;"[..], b"10;", b"11;", b"12;"]
                .iter()
                .any(|n| body.starts_with(n) && body.ends_with(b"?"));
            // Titles and desktop notifications, which herdr shows.
            let notice = [&b"0;"[..], b"1;", b"2;", b"9;", b"777;"]
                .iter()
                .any(|n| body.starts_with(n));
            (body.starts_with(b"52;") || color_query || notice).then(forward)
        }
        // DECRQSS and XTGETTCAP.
        [0x1b, b'P', b'$' | b'+', b'q', ..] => Some(forward()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &[u8]) -> Piece {
        Piece::Text(s.to_vec())
    }

    fn forward(s: &[u8]) -> Piece {
        Piece::Forward {
            emulate: s.to_vec(),
            send: s.to_vec(),
        }
    }

    #[test]
    fn drawing_output_stays_with_the_emulator() {
        let mut scanner = Scanner::default();
        let drawing = b"hi \x1b[1;31mred\x1b[0m\x1b[2J\x1b[?1049h\x1b(B";
        assert_eq!(scanner.feed(drawing), vec![text(drawing)]);
    }

    #[test]
    fn bells_titles_and_notifications_reach_the_terminal() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed(b"a\x07b\x1b]0;title\x07\x1b]9;done\x1b\\\x1b]777;notify;t;b\x07\x07"),
            vec![
                text(b"a"),
                forward(b"\x07"),
                text(b"b"),
                forward(b"\x1b]0;title\x07"),
                forward(b"\x1b]9;done\x1b\\"),
                forward(b"\x1b]777;notify;t;b\x07"),
                forward(b"\x07"),
            ]
        );
        // A hyperlink is drawing state, so it stays with the emulator.
        assert_eq!(scanner.feed(b"\x1b]8;;u\x07"), vec![text(b"\x1b]8;;u\x07")]);
    }

    #[test]
    fn terminal_queries_and_untracked_modes_are_forwarded_in_order() {
        let mut scanner = Scanner::default();
        let pieces = scanner.feed(
            b"a\x1b[>1u\x1b[cb\x1b[>q\x1b[6 q\x1b[?2026$p\x1b]11;?\x1b\\\x1b]52;c;aGk=\x07\x1bP$qm\x1b\\c",
        );
        assert_eq!(
            pieces,
            vec![
                text(b"a"),
                forward(b"\x1b[>1u"),
                forward(b"\x1b[c"),
                text(b"b"),
                forward(b"\x1b[>q"),
                forward(b"\x1b[6 q"),
                forward(b"\x1b[?2026$p"),
                forward(b"\x1b]11;?\x1b\\"),
                forward(b"\x1b]52;c;aGk=\x07"),
                forward(b"\x1bP$qm\x1b\\"),
                text(b"c"),
            ]
        );
        // Focus reports are forwarded alone; the emulator still sees the rest.
        assert_eq!(
            scanner.feed(b"\x1b[?1049;1004h"),
            vec![Piece::Forward {
                emulate: b"\x1b[?1049;1004h".to_vec(),
                send: b"\x1b[?1004h".to_vec(),
            }]
        );
        // modifyOtherKeys, which Herdr must see to encode keys for the popup.
        assert_eq!(scanner.feed(b"\x1b[>4;2m"), vec![forward(b"\x1b[>4;2m")]);
        assert_eq!(scanner.feed(b"\x1b[>4n"), vec![forward(b"\x1b[>4n")]);
        // Pixel-size and color-scheme queries go to the real terminal.
        assert_eq!(scanner.feed(b"\x1b[16t"), vec![forward(b"\x1b[16t")]);
        assert_eq!(scanner.feed(b"\x1b[14t"), vec![forward(b"\x1b[14t")]);
        assert_eq!(scanner.feed(b"\x1b[?996n"), vec![forward(b"\x1b[?996n")]);
        // An OSC that sets a color is drawing state, not a query.
        assert_eq!(
            scanner.feed(b"\x1b]11;#000000\x07"),
            vec![text(b"\x1b]11;#000000\x07")]
        );
    }

    #[test]
    fn screen_queries_are_answered_from_the_emulator() {
        let mut scanner = Scanner::default();
        assert_eq!(
            scanner.feed(b"x\x1b[6ny"),
            vec![
                text(b"x"),
                Piece::Query(Query::CursorPosition, b"\x1b[6n".to_vec()),
                text(b"y"),
            ]
        );
        assert_eq!(
            Query::CursorPosition.reply((0, 4), (24, 80)),
            b"\x1b[1;5R".to_vec()
        );
        assert_eq!(
            Query::TextAreaSize.reply((0, 0), (30, 100)),
            b"\x1b[8;30;100t".to_vec()
        );
    }

    #[test]
    fn sequences_cut_off_between_reads_are_held_until_complete() {
        let mut scanner = Scanner::default();
        assert_eq!(scanner.feed(b"ab\x1b[>"), vec![text(b"ab")]);
        assert_eq!(scanner.feed(b"1u"), vec![forward(b"\x1b[>1u")]);
        assert_eq!(scanner.feed(b"\x1b]52;c;"), vec![]);
        assert_eq!(scanner.feed(b"aGk=\x1b"), vec![]);
        assert_eq!(
            scanner.feed(b"\\z"),
            vec![forward(b"\x1b]52;c;aGk=\x1b\\"), text(b"z")]
        );
        assert_eq!(scanner.feed(b"\x1b"), vec![]);
        assert_eq!(scanner.feed(b"[0m"), vec![text(b"\x1b[0m")]);
        // A lone ESC does not swallow the ESC of the query after it.
        assert_eq!(scanner.feed(b"\x1b"), vec![]);
        assert_eq!(
            scanner.feed(b"\x1b[6n"),
            vec![
                text(b"\x1b"),
                Piece::Query(Query::CursorPosition, b"\x1b[6n".to_vec()),
            ]
        );
    }
}
