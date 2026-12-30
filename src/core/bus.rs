//! KiCad-style bus-name semantics: parsing, normalization, member expansion.
//!
//! A [`BusName`] is a hard-validated value: it can only exist in one of two
//! normalized forms, and it (de)serializes through its canonical string so a
//! malformed bus name can never enter the document via JSON.
//!
//! * **Vector** — `NAME[a..b]`, inclusive on both ends, either direction. The
//!   parser normalizes the range to `lo <= hi`; vector *direction is discarded*
//!   (member identity is direction-independent, so `DATA[7..0]` and
//!   `DATA[0..7]` are the same bus). Member `i` has canonical net name
//!   `format!("{base}{i}")` (e.g. `DATA3`), matching KiCad's flattened vector
//!   member naming.
//! * **Group** — `NAME{SIG1 SIG2 ...}`, an explicit member list. Members are
//!   sorted and de-duplicated so equality (and therefore member-wise
//!   unification) is set-based and order-independent. Member `m` has canonical
//!   net name `format!("{base}.{m}")` (e.g. `USB.DP`), matching KiCad's
//!   dotted group-member naming and avoiding cross-bus collisions.
//!
//! Nesting is *not* supported and is rejected at parse time.

use std::collections::HashSet;
use std::iter::FusedIterator;
use std::ops::RangeInclusive;
use std::slice;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusNameError {
    #[error("bus name is empty")]
    Empty,
    #[error("bus base name '{0}' is empty or contains invalid characters")]
    InvalidBase(String),
    #[error("bus vector range '{0}' is not a pair of integers")]
    InvalidRange(String),
    #[error("bus group has no members")]
    EmptyGroup,
    #[error("bus group member '{0}' is empty or contains invalid characters")]
    InvalidMember(String),
    #[error("bus group has a duplicate member '{0}'")]
    DuplicateMember(String),
    #[error("nested bus expressions are not supported")]
    Nested,
    #[error("'{0}' is not a bus expression (needs [a..b] or {{...}})")]
    NotABus(String),
}

/// A parsed, normalized bus name with member semantics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BusName {
    /// `base[lo..hi]`, normalized so `lo <= hi`; members are `lo..=hi`.
    Vector { base: String, lo: u32, hi: u32 },
    /// `base{members}`, members sorted and de-duplicated.
    Group { base: String, members: Vec<String> },
}

impl BusName {
    /// Parse a bus expression. A scalar with no `[]`/`{}` is *not* a bus and is
    /// rejected with [`BusNameError::NotABus`]; use [`BusName::single_group`] to
    /// build a one-member group from a scalar (the migration path).
    pub fn parse(input: &str) -> Result<Self, BusNameError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(BusNameError::Empty);
        }
        match (trimmed.find('{'), trimmed.find('[')) {
            // Whichever punctuation appears first selects the form; a `{` before
            // any `[` is a group, otherwise a `[` makes it a vector.
            (Some(brace), bracket) if bracket.is_none_or(|b| brace < b) => {
                Self::parse_group(trimmed, brace)
            }
            (_, Some(bracket)) => Self::parse_vector(trimmed, bracket),
            (Some(brace), None) => Self::parse_group(trimmed, brace),
            (None, None) => Err(BusNameError::NotABus(trimmed.to_string())),
        }
    }

    fn parse_group(trimmed: &str, brace: usize) -> Result<Self, BusNameError> {
        if !trimmed.ends_with('}') {
            return Err(BusNameError::NotABus(trimmed.to_string()));
        }
        let base = &trimmed[..brace];
        validate_base(base)?;
        let body = &trimmed[brace + 1..trimmed.len() - 1];
        if body.contains('{') || body.contains('}') || body.contains('[') || body.contains(']') {
            return Err(BusNameError::Nested);
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let mut members: Vec<String> = Vec::new();
        for token in body.split_whitespace() {
            validate_member(token)?;
            if !seen.insert(token) {
                return Err(BusNameError::DuplicateMember(token.to_string()));
            }
            members.push(token.to_string());
        }
        if members.is_empty() {
            return Err(BusNameError::EmptyGroup);
        }
        members.sort();
        Ok(BusName::Group {
            base: base.to_string(),
            members,
        })
    }

    fn parse_vector(trimmed: &str, bracket: usize) -> Result<Self, BusNameError> {
        if !trimmed.ends_with(']') {
            return Err(BusNameError::NotABus(trimmed.to_string()));
        }
        let base = &trimmed[..bracket];
        validate_base(base)?;
        let body = &trimmed[bracket + 1..trimmed.len() - 1];
        if body.contains('[') || body.contains(']') || body.contains('{') || body.contains('}') {
            return Err(BusNameError::Nested);
        }
        let (first, second) = body
            .split_once("..")
            .ok_or_else(|| BusNameError::InvalidRange(body.to_string()))?;
        let first: u32 = first
            .trim()
            .parse()
            .map_err(|_| BusNameError::InvalidRange(body.to_string()))?;
        let second: u32 = second
            .trim()
            .parse()
            .map_err(|_| BusNameError::InvalidRange(body.to_string()))?;
        let (lo, hi) = (first.min(second), first.max(second));
        Ok(BusName::Vector {
            base: base.to_string(),
            lo,
            hi,
        })
    }

    /// Build a one-member group bus `base{base}` from a scalar name. Used by the
    /// legacy-stub migration, which has only a plain net name to work with.
    pub fn single_group(base: &str) -> Result<Self, BusNameError> {
        validate_base(base)?;
        validate_member(base)?;
        Ok(BusName::Group {
            base: base.to_string(),
            members: vec![base.to_string()],
        })
    }

    /// The base identifier shared by every member.
    pub fn base(&self) -> &str {
        match self {
            BusName::Vector { base, .. } | BusName::Group { base, .. } => base,
        }
    }

    /// Number of members this bus expands to.
    pub fn member_count(&self) -> usize {
        match self {
            BusName::Vector { lo, hi, .. } => {
                usize::try_from(u64::from(*hi - *lo) + 1).unwrap_or(usize::MAX)
            }
            BusName::Group { members, .. } => members.len(),
        }
    }

    /// The vector span (member count) if this is a vector bus, else `None`.
    /// Used by resource-limit checks.
    pub fn vector_span(&self) -> Option<usize> {
        match self {
            BusName::Vector { lo, hi, .. } => {
                Some(usize::try_from(u64::from(*hi - *lo) + 1).unwrap_or(usize::MAX))
            }
            BusName::Group { .. } => None,
        }
    }

    /// Exact byte length of `self.to_string()`, computed without allocating.
    pub(crate) fn display_len(&self) -> usize {
        match self {
            BusName::Vector { base, lo, hi } => base
                .len()
                .saturating_add(4) // `[` + `..` + `]`
                .saturating_add(decimal_digits(*lo))
                .saturating_add(decimal_digits(*hi)),
            BusName::Group { base, members } => {
                let members_len: usize = members.iter().map(String::len).sum();
                let spaces = members.len().saturating_sub(1);
                base.len()
                    .saturating_add(2) // `{` + `}`
                    .saturating_add(members_len)
                    .saturating_add(spaces)
            }
        }
    }

    /// Lazy iterator over the canonical net names of every member, in
    /// deterministic order. Members are formatted only as yielded, so wide
    /// vectors like `D[0..1000000]` allocate nothing until iterated.
    pub fn member_nets_iter(&self) -> BusMemberIter<'_> {
        let inner = match self {
            BusName::Vector { base, lo, hi } => BusMemberIterInner::Vector {
                base: base.as_str(),
                range: *lo..=*hi,
            },
            BusName::Group { base, members } => BusMemberIterInner::Group {
                base: base.as_str(),
                members: members.iter(),
            },
        };
        BusMemberIter { inner }
    }

    /// Returns the 0-based `index`-th canonical member net name without
    /// expanding any other member.
    pub fn member_net(&self, index: usize) -> Option<String> {
        match self {
            BusName::Vector { base, lo, hi } => {
                let offset = u32::try_from(index).ok()?;
                let value = lo.checked_add(offset)?;
                (value <= *hi).then(|| format!("{base}{value}"))
            }
            BusName::Group { base, members } => {
                members.get(index).map(|member| format!("{base}.{member}"))
            }
        }
    }

    /// The canonical net names of every member, in deterministic order.
    /// Allocates every member eagerly; prefer [`Self::member_nets_iter`] or
    /// [`Self::member_net`] when only a subset is needed.
    pub fn member_nets(&self) -> Vec<String> {
        self.member_nets_iter().collect()
    }

    /// Whether `net_name` is the canonical net name of one of this bus's
    /// members. Allocation-free (never expands a huge vector).
    pub fn contains_member(&self, net_name: &str) -> bool {
        match self {
            BusName::Vector { base, lo, hi } => {
                let Some(suffix) = net_name.strip_prefix(base.as_str()) else {
                    return false;
                };
                // Reject empty, signed, and non-canonical (leading-zero) suffixes.
                if suffix.is_empty()
                    || (suffix.len() > 1 && suffix.starts_with('0'))
                    || !suffix.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return false;
                }
                suffix
                    .parse::<u32>()
                    .is_ok_and(|index| *lo <= index && index <= *hi)
            }
            BusName::Group { base, members } => {
                let Some(rest) = net_name.strip_prefix(base.as_str()) else {
                    return false;
                };
                let Some(member) = rest.strip_prefix('.') else {
                    return false;
                };
                members
                    .binary_search_by(|existing| existing.as_str().cmp(member))
                    .is_ok()
                    || members.iter().any(|existing| existing == member)
            }
        }
    }
}

/// Lazy iterator returned by [`BusName::member_nets_iter`].
#[derive(Debug, Clone)]
pub struct BusMemberIter<'a> {
    inner: BusMemberIterInner<'a>,
}

#[derive(Debug, Clone)]
enum BusMemberIterInner<'a> {
    Vector {
        base: &'a str,
        range: RangeInclusive<u32>,
    },
    Group {
        base: &'a str,
        members: slice::Iter<'a, String>,
    },
}

impl Iterator for BusMemberIter<'_> {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            BusMemberIterInner::Vector { base, range } => {
                range.next().map(|index| format!("{base}{index}"))
            }
            BusMemberIterInner::Group { base, members } => {
                members.next().map(|member| format!("{base}.{member}"))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            BusMemberIterInner::Vector { range, .. } => range.size_hint(),
            BusMemberIterInner::Group { members, .. } => members.size_hint(),
        }
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        match &mut self.inner {
            BusMemberIterInner::Vector { base, range } => {
                range.nth(n).map(|index| format!("{base}{index}"))
            }
            BusMemberIterInner::Group { base, members } => {
                members.nth(n).map(|member| format!("{base}.{member}"))
            }
        }
    }
}

impl DoubleEndedIterator for BusMemberIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            BusMemberIterInner::Vector { base, range } => {
                range.next_back().map(|index| format!("{base}{index}"))
            }
            BusMemberIterInner::Group { base, members } => {
                members.next_back().map(|member| format!("{base}.{member}"))
            }
        }
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        match &mut self.inner {
            BusMemberIterInner::Vector { base, range } => {
                range.nth_back(n).map(|index| format!("{base}{index}"))
            }
            BusMemberIterInner::Group { base, members } => {
                members.nth_back(n).map(|member| format!("{base}.{member}"))
            }
        }
    }
}

impl FusedIterator for BusMemberIter<'_> {}

fn decimal_digits(mut value: u32) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// A base is valid if it is non-empty and contains no whitespace or bus
/// punctuation (`[]{}`). A `[`/`{` in the base means a nested expression.
fn validate_base(base: &str) -> Result<(), BusNameError> {
    if base.is_empty() {
        return Err(BusNameError::InvalidBase(base.to_string()));
    }
    if base.contains('[') || base.contains('{') {
        return Err(BusNameError::Nested);
    }
    if base
        .chars()
        .any(|character| character.is_whitespace() || matches!(character, ']' | '}'))
    {
        return Err(BusNameError::InvalidBase(base.to_string()));
    }
    Ok(())
}

/// A group member is valid if it is non-empty, whitespace-free, carries no bus
/// punctuation, and no `.` (the group net-name separator).
fn validate_member(member: &str) -> Result<(), BusNameError> {
    if member.is_empty() {
        return Err(BusNameError::InvalidMember(member.to_string()));
    }
    if member.contains('[') || member.contains('{') || member.contains(']') || member.contains('}')
    {
        return Err(BusNameError::Nested);
    }
    if member
        .chars()
        .any(|character| character.is_whitespace() || character == '.')
    {
        return Err(BusNameError::InvalidMember(member.to_string()));
    }
    Ok(())
}

impl std::fmt::Display for BusName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BusName::Vector { base, lo, hi } => write!(formatter, "{base}[{lo}..{hi}]"),
            BusName::Group { base, members } => {
                write!(formatter, "{base}{{{}}}", members.join(" "))
            }
        }
    }
}

impl Serialize for BusName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BusName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        BusName::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_parses_and_normalizes_direction() {
        let ascending = BusName::parse("DATA[0..3]").expect("valid");
        let descending = BusName::parse("DATA[3..0]").expect("valid");
        assert_eq!(ascending, descending, "direction is normalized away");
        assert_eq!(
            ascending,
            BusName::Vector {
                base: "DATA".into(),
                lo: 0,
                hi: 3,
            }
        );
        assert_eq!(ascending.member_count(), 4);
        assert_eq!(
            ascending.member_nets(),
            vec!["DATA0", "DATA1", "DATA2", "DATA3"]
        );
    }

    #[test]
    fn single_index_vector_is_one_member() {
        let single = BusName::parse("A[0..0]").expect("valid");
        assert_eq!(single.member_count(), 1);
        assert_eq!(single.member_nets(), vec!["A0"]);
        assert!(single.contains_member("A0"));
        assert!(!single.contains_member("A1"));
    }

    #[test]
    fn group_parses_sorts_and_dedups_semantics() {
        let one = BusName::parse("USB{DP DM}").expect("valid");
        let two = BusName::parse("USB{DM DP}").expect("valid");
        assert_eq!(one, two, "member order is normalized away");
        assert_eq!(one.member_nets(), vec!["USB.DM", "USB.DP"]);
        assert!(one.contains_member("USB.DP"));
        assert!(!one.contains_member("USB.CC"));
        assert!(!one.contains_member("DP"));
    }

    #[test]
    fn duplicate_group_member_is_rejected() {
        assert_eq!(
            BusName::parse("X{A A}"),
            Err(BusNameError::DuplicateMember("A".into()))
        );
    }

    #[test]
    fn empty_and_scalar_names_are_rejected() {
        assert_eq!(BusName::parse(""), Err(BusNameError::Empty));
        assert_eq!(BusName::parse("   "), Err(BusNameError::Empty));
        assert!(matches!(
            BusName::parse("DATA"),
            Err(BusNameError::NotABus(_))
        ));
        assert!(matches!(
            BusName::parse("{A}"),
            Err(BusNameError::InvalidBase(_))
        ));
        assert_eq!(BusName::parse("X{}"), Err(BusNameError::EmptyGroup));
    }

    #[test]
    fn nesting_is_rejected() {
        assert_eq!(BusName::parse("A[0..1][0..1]"), Err(BusNameError::Nested));
        assert_eq!(BusName::parse("A{B{C}}"), Err(BusNameError::Nested));
        assert_eq!(BusName::parse("A{B[0..1]}"), Err(BusNameError::Nested));
    }

    #[test]
    fn malformed_and_wide_ranges() {
        assert!(matches!(
            BusName::parse("A[0..2..3]"),
            Err(BusNameError::InvalidRange(_))
        ));
        assert!(matches!(
            BusName::parse("A[-1..3]"),
            Err(BusNameError::InvalidRange(_))
        ));
        assert!(matches!(
            BusName::parse("A[0..99999999999]"),
            Err(BusNameError::InvalidRange(_))
        ));
        assert!(matches!(
            BusName::parse("A[0]"),
            Err(BusNameError::InvalidRange(_))
        ));

        // Huge ranges parse without expanding members in memory.
        let wide = BusName::parse("D[0..1000000]").expect("wide range is allowed");
        let wide_rev = BusName::parse("D[1000000..0]").expect("reversed wide range is allowed");
        assert_eq!(wide, wide_rev);
        assert_eq!(wide.member_count(), 1_000_001);
        assert_eq!(wide.vector_span(), Some(1_000_001));
        assert!(wide.contains_member("D0"));
        assert!(wide.contains_member("D500000"));
        assert!(wide.contains_member("D1000000"));
        assert!(!wide.contains_member("D1000001"));
        assert_eq!(wide.member_net(0).as_deref(), Some("D0"));
        assert_eq!(wide.member_net(500_000).as_deref(), Some("D500000"));
        assert_eq!(wide.member_net(1_000_000).as_deref(), Some("D1000000"));
        assert_eq!(wide.member_net(1_000_001), None);

        // Lazy iterator skips and slices in O(1) without expanding the rest.
        let slice: Vec<String> = wide.member_nets_iter().skip(999_998).collect();
        assert_eq!(slice, vec!["D999998", "D999999", "D1000000"]);
        let mut iter = wide.member_nets_iter();
        assert_eq!(iter.next().as_deref(), Some("D0"));
        assert_eq!(iter.next_back().as_deref(), Some("D1000000"));

        // Full u32 span does not overflow or allocate members.
        let full = BusName::parse("BIG[0..4294967295]").expect("full u32 range");
        assert!(full.contains_member("BIG0"));
        assert!(full.contains_member("BIG4294967295"));
        assert_eq!(full.member_net(0).as_deref(), Some("BIG0"));
    }

    #[test]
    fn display_len_matches_formatted_string() {
        for input in [
            "DATA[7..0]",
            "USB{DM DP}",
            "N[0..0]",
            "D[0..1000000]",
            "BIG[0..4294967295]",
            "ADDR{a b c}",
        ] {
            let parsed = BusName::parse(input).expect("valid");
            assert_eq!(parsed.display_len(), parsed.to_string().len());
        }
    }

    #[test]
    fn display_round_trips_through_parse() {
        for input in ["DATA[7..0]", "USB{DM DP}", "N[0..0]", "ADDR{a b c}"] {
            let parsed = BusName::parse(input).expect("valid");
            let reparsed = BusName::parse(&parsed.to_string()).expect("valid");
            assert_eq!(parsed, reparsed);
        }
    }

    #[test]
    fn single_group_from_scalar() {
        let bus = BusName::single_group("DATA").expect("valid");
        assert_eq!(bus.member_nets(), vec!["DATA.DATA"]);
        assert!(bus.contains_member("DATA.DATA"));
    }

    #[test]
    fn contains_member_rejects_non_canonical_index() {
        let bus = BusName::parse("A[0..15]").expect("valid");
        assert!(bus.contains_member("A0"));
        assert!(bus.contains_member("A7"));
        assert!(!bus.contains_member("A07"), "leading zero is not canonical");
        assert!(!bus.contains_member("A+7"), "leading plus is not canonical");
        assert!(!bus.contains_member("A-1"), "negative is not canonical");
        assert!(!bus.contains_member("A"), "empty index is not a member");
        assert!(!bus.contains_member("A16"), "out of range");
    }

    #[test]
    fn serde_round_trips_and_rejects_malformed() {
        let bus = BusName::parse("DATA[0..3]").expect("valid");
        let json = serde_json::to_string(&bus).expect("serialize");
        assert_eq!(json, "\"DATA[0..3]\"");
        let back: BusName = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(bus, back);
        assert!(serde_json::from_str::<BusName>("\"DATA\"").is_err());
        assert!(serde_json::from_str::<BusName>("\"A[9..9][0..1]\"").is_err());
    }
}
