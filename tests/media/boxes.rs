pub(super) fn full_mp4_box(name: &[u8; 4], version: u8, flags: u32, payload: Vec<u8>) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(version);
    let flags = flags.to_be_bytes();
    body.extend(&flags[1..]);
    body.extend(payload);
    mp4_box(name, body)
}

pub(super) fn mp4_box(name: &[u8; 4], payload: Vec<u8>) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(
        u32::try_from(payload.len() + 8)
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    bytes.extend(name);
    bytes.extend(payload);
    bytes
}
