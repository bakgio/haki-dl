//! Match longer byte-order marks first, even when a read splits the prefix.
#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf16(bool),
    Utf32(bool),
}

const MARKS: &[(&[u8], Encoding)] = &[
    (&[0xff, 0xfe, 0, 0], Encoding::Utf32(false)),
    (&[0, 0, 0xfe, 0xff], Encoding::Utf32(true)),
    (&[0xef, 0xbb, 0xbf], Encoding::Utf8),
    (&[0xff, 0xfe], Encoding::Utf16(false)),
    (&[0xfe, 0xff], Encoding::Utf16(true)),
];

pub(crate) fn possible_mark(bytes: &[u8]) -> bool {
    MARKS
        .iter()
        .any(|(mark, _)| bytes.starts_with(mark) || mark.starts_with(bytes))
}

pub(crate) fn decode(bytes: &[u8], charset: Option<&str>) -> Option<String> {
    let (encoding, bytes) = MARKS
        .iter()
        .find_map(|&(prefix, encoding)| bytes.strip_prefix(prefix).map(|rest| (encoding, rest)))
        .or_else(|| {
            let encoding = match charset? {
                "utf-16" | "utf-16le" => Encoding::Utf16(false),
                "utf-16be" => Encoding::Utf16(true),
                "utf-32" | "utf-32le" => Encoding::Utf32(false),
                "utf-32be" => Encoding::Utf32(true),
                _ => return None,
            };
            Some((encoding, bytes))
        })?;
    let (mut text, tail) = match encoding {
        Encoding::Utf8 => return Some(String::from_utf8_lossy(bytes).into_owned()),
        Encoding::Utf16(be) => {
            let (units, tail) = bytes.as_chunks::<2>();
            let read = if be {
                u16::from_be_bytes
            } else {
                u16::from_le_bytes
            };
            (
                char::decode_utf16(units.iter().copied().map(read))
                    .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect::<String>(),
                tail,
            )
        }
        Encoding::Utf32(be) => {
            let (units, tail) = bytes.as_chunks::<4>();
            let read = if be {
                u32::from_be_bytes
            } else {
                u32::from_le_bytes
            };
            (
                units
                    .iter()
                    .copied()
                    .map(read)
                    .map(|n| char::from_u32(n).unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
                tail,
            )
        }
    };
    if !tail.is_empty() {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    Some(text)
}
