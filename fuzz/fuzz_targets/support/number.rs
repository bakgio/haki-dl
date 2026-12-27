// Keep short inputs useful while allowing full-width durations and bitrates.
pub fn number(data: &[u8], index: usize, min: u32, max: u32) -> u32 {
    let mut bytes = [0; 4];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = data.get(index + 8 * i).copied().unwrap_or_default();
    }
    let width = u64::from(max - min) + 1;
    min + (u64::from(u32::from_le_bytes(bytes)) % width) as u32
}
