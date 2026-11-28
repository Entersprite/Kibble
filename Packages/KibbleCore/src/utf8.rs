pub(super) fn utf8_scalar_width(bytes: &[u8]) -> Result<Option<usize>, ()> {
    let Some((&first, tail)) = bytes.split_first() else {
        return Ok(None);
    };
    let width = match first {
        0..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Err(()),
    };
    let mut continuation = tail.iter();
    for index in 1..width {
        let Some(&byte) = continuation.next() else {
            return Ok(None);
        };
        // Exclude overlong forms, surrogates and values above U+10FFFF.
        let allowed = match (first, index) {
            (0xe0, 1) => 0xa0..=0xbf,
            (0xed, 1) => 0x80..=0x9f,
            (0xf0, 1) => 0x90..=0xbf,
            (0xf4, 1) => 0x80..=0x8f,
            _ => 0x80..=0xbf,
        };
        if !allowed.contains(&byte) {
            return Err(());
        }
    }
    Ok(Some(width))
}
