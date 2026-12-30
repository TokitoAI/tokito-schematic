//! Reference designators ("R5", "C12"): the one rule for picking the next free
//! one, shared by the editor and by the repair of colliding creates.

/// Split a reference into its prefix (the leading non-digits) and its number
/// (the trailing digits). `None` when it has no number, or when digits are
/// followed by anything else ("R1A2").
pub fn split(reference: &str) -> Option<(&str, u32)> {
    let digits_at = reference.find(|c: char| c.is_ascii_digit())?;
    let (prefix, digits) = reference.split_at(digits_at);
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((prefix, digits.parse().ok()?))
}

/// The next free reference for `prefix`: the prefix and one more than the
/// highest number any of `used` has under that prefix.
pub fn next_free<'a>(prefix: &str, used: impl Iterator<Item = &'a str>) -> String {
    let max = used
        .filter_map(split)
        .filter(|(used_prefix, _)| *used_prefix == prefix)
        .map(|(_, number)| number)
        .max()
        .unwrap_or(0);
    format!("{prefix}{}", max.saturating_add(1))
}
