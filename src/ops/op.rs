use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;

/// An object version: the server sequence number of the transaction that last
/// wrote the object. `0` means no recorded version (see [`crate::ops::Revs`]).
pub type Rev = u64;

/// Which document an op batch belongs to. Part of the wire envelope, so a
/// schematic batch can never be decoded as a PCB one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DocKind {
    Schematic,
    Pcb,
    Bom,
}

impl DocKind {
    /// The stored and wire name (`doc_outbox_docs.doc`, the account's
    /// document id, the live-docs lock key).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schematic => "schematic",
            Self::Pcb => "pcb",
            Self::Bom => "bom",
        }
    }

    /// [`DocKind::as_str`] backwards; `None` for an unknown name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "schematic" => Some(Self::Schematic),
            "pcb" => Some(Self::Pcb),
            "bom" => Some(Self::Bom),
            _ => None,
        }
    }
}

/// What a transaction is: a new edit, or the editor's undo or redo of an
/// earlier one. Sent with the transaction (absent on the wire = an edit), so
/// the account can leave out what someone else wrote since.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Intent {
    Edit = 1,
    Undo = 2,
    Redo = 3,
}

impl Intent {
    /// The stored code (`doc_outbox_txs.intent`).
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: i16) -> Option<Self> {
        match code {
            1 => Some(Self::Edit),
            2 => Some(Self::Undo),
            3 => Some(Self::Redo),
            _ => None,
        }
    }

    /// The wire name of an undo or redo; `None` for an edit, which is sent
    /// without one.
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Edit => None,
            Self::Undo => Some("undo"),
            Self::Redo => Some("redo"),
        }
    }
}

/// One replicated change to one object.
///
/// Values are absolute, never deltas: replaying an op twice is the same as
/// replaying it once, and the last write of a register wins whole.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields, bound = "")]
pub enum Op<D: Document> {
    /// Create the object (`base_rev: None`) or replace it whole
    /// (`base_rev: Some(version seen)`). Objects without registers change
    /// this way.
    Put {
        key: D::Key,
        value: D::Value,
        base_rev: Option<Rev>,
    },
    /// Write one register of an existing object.
    Set {
        key: D::Key,
        reg: D::Reg,
        base_rev: Rev,
    },
    /// Remove an existing object.
    Delete { key: D::Key, base_rev: Rev },
}

// By hand: derives would demand `D: Clone + Debug + PartialEq` of the
// document type itself, not just of its keys, values and registers.
impl<D: Document> Clone for Op<D> {
    fn clone(&self) -> Self {
        match self {
            Op::Put {
                key,
                value,
                base_rev,
            } => Op::Put {
                key: key.clone(),
                value: value.clone(),
                base_rev: *base_rev,
            },
            Op::Set { key, reg, base_rev } => Op::Set {
                key: key.clone(),
                reg: reg.clone(),
                base_rev: *base_rev,
            },
            Op::Delete { key, base_rev } => Op::Delete {
                key: key.clone(),
                base_rev: *base_rev,
            },
        }
    }
}

impl<D: Document> PartialEq for Op<D> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Op::Put {
                    key,
                    value,
                    base_rev,
                },
                Op::Put {
                    key: k,
                    value: v,
                    base_rev: r,
                },
            ) => key == k && value == v && base_rev == r,
            (
                Op::Set { key, reg, base_rev },
                Op::Set {
                    key: k,
                    reg: g,
                    base_rev: r,
                },
            ) => key == k && reg == g && base_rev == r,
            (
                Op::Delete { key, base_rev },
                Op::Delete {
                    key: k,
                    base_rev: r,
                },
            ) => key == k && base_rev == r,
            _ => false,
        }
    }
}

impl<D: Document> std::fmt::Debug for Op<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Op::Put {
                key,
                value,
                base_rev,
            } => f
                .debug_struct("Put")
                .field("key", key)
                .field("value", value)
                .field("base_rev", base_rev)
                .finish(),
            Op::Set { key, reg, base_rev } => f
                .debug_struct("Set")
                .field("key", key)
                .field("reg", reg)
                .field("base_rev", base_rev)
                .finish(),
            Op::Delete { key, base_rev } => f
                .debug_struct("Delete")
                .field("key", key)
                .field("base_rev", base_rev)
                .finish(),
        }
    }
}

impl<D: Document> Op<D> {
    pub fn key(&self) -> &D::Key {
        match self {
            Op::Put { key, .. } | Op::Set { key, .. } | Op::Delete { key, .. } => key,
        }
    }

    /// The version this op expects the object to have, `None` for a create.
    pub fn base_rev(&self) -> Option<Rev> {
        match self {
            Op::Put { base_rev, .. } => *base_rev,
            Op::Set { base_rev, .. } | Op::Delete { base_rev, .. } => Some(*base_rev),
        }
    }
}

/// A difference found by [`Document::changes`], before versions are attached.
pub enum Change<D: Document> {
    Create(D::Key, D::Value),
    Replace(D::Key, D::Value),
    Set(D::Key, D::Reg),
    Delete(D::Key),
}

/// Why a document refused one raw op. Static, so a refusal never allocates.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Refusal {
    #[error("the object does not exist")]
    Missing,
    #[error("the object already exists")]
    Exists,
    #[error("the register does not belong to this kind of object")]
    WrongRegister,
    #[error("the value does not belong to this kind of object")]
    WrongValue,
    #[error("the value carries a different id than its key")]
    IdMismatch,
    #[error("the target sheet does not exist")]
    MissingSheet,
    #[error("the sheet still holds objects")]
    SheetNotEmpty,
    #[error("the document object can only be changed register by register")]
    Singleton,
    #[error("the value is out of range for every replica")]
    InvalidValue,
}

/// Serialize a page size only when both dimensions can round-trip through JSON.
pub(crate) fn finite_size<S: serde::Serializer>(
    value: &crate::core::Size,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if !value.width.is_finite() || !value.height.is_finite() {
        return Err(serde::ser::Error::custom(
            "a non-finite page size cannot be replicated",
        ));
    }
    value.serialize(serializer)
}

/// A document that ops can describe: keyed objects split into registers.
///
/// Implementations are pure state assignment. They check that an op fits
/// the document's shape (the object exists, the register belongs to its kind,
/// the target sheet exists) but never the editing rules (locks, routed
/// copper, name uniqueness): the validation pipeline runs those on the result.
pub trait Document: Sized {
    const KIND: DocKind;
    type Key: Clone + Debug + Ord + Serialize + DeserializeOwned;
    type Value: Clone + Debug + PartialEq + Serialize + DeserializeOwned;
    type Reg: Clone + Debug + PartialEq + Serialize + DeserializeOwned;

    /// Every replicated difference between `before` and `after`, each object
    /// and register at most once, in an order [`crate::ops::apply`] accepts:
    /// containers are created before their contents and deleted after them.
    /// Unchanged objects and registers produce nothing.
    fn changes(before: &Self, after: &Self, out: &mut dyn FnMut(Change<Self>));

    fn contains(&self, key: &Self::Key) -> bool;

    /// The document as a fresh start compares it, or None to compare it as is. A BOM leaves out the symbol/value a derived part's attributes are filled with locally (tokito#1669), so that fill alone never reads as a different account copy.
    fn fresh_fit_view(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// Insert or replace the object, returning the value it replaced.
    fn put(&mut self, key: &Self::Key, value: Self::Value) -> Result<Option<Self::Value>, Refusal>;

    /// Write one register, returning its previous value.
    fn set(&mut self, key: &Self::Key, reg: Self::Reg) -> Result<Self::Reg, Refusal>;

    /// Remove the object, returning its value.
    fn delete(&mut self, key: &Self::Key) -> Result<Self::Value, Refusal>;

    /// Refuse an incoming value no replica can hold. Checked on the ops a
    /// batch brings, never on the inverses a rollback replays: those carry
    /// what the document already held.
    fn admit_value(value: &Self::Value) -> Result<(), Refusal> {
        let _ = value;
        Ok(())
    }

    /// As [`Document::admit_value`], for a register.
    fn admit_reg(reg: &Self::Reg) -> Result<(), Refusal> {
        let _ = reg;
        Ok(())
    }

    /// Whether the key names its content (a library symbol by its library
    /// id), so two creates of it are one object, not a collision.
    fn content_addressed(key: &Self::Key) -> bool {
        let _ = key;
        false
    }

    /// Whether an undo of `key` gives way to another client's later write.
    fn undo_gives_way(_key: &Self::Key) -> bool {
        true
    }

    /// Which part of its object a register writes: two sets of one object
    /// with equal slots overwrite each other whole. Exhaustive in every
    /// document, so a new register cannot compile without one.
    fn reg_slot(reg: &Self::Reg) -> RegSlot<'_>;

    /// Whether other objects live inside this one (a schematic sheet), so
    /// whether creating or deleting it depends on, or decides, where other
    /// objects may be.
    fn container(key: &Self::Key) -> bool {
        let _ = key;
        false
    }
}

/// The part of an object one register writes: its wire name (the register's
/// serde tag, frozen by the wire format) and, for a register that is one
/// entry of a string map (a symbol field, a title-block key), that entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegSlot<'a> {
    pub name: &'static str,
    pub entry: Option<&'a str>,
}

/// An owned [`RegSlot`]: a register's identity inside its object, usable as a
/// map key.
pub type SlotId = (&'static str, Option<String>);

impl RegSlot<'_> {
    pub fn id(self) -> SlotId {
        (self.name, self.entry.map(str::to_owned))
    }
}

impl<'a> RegSlot<'a> {
    pub const fn whole(name: &'static str) -> Self {
        Self { name, entry: None }
    }

    pub const fn entry(name: &'static str, entry: &'a str) -> Self {
        Self {
            name,
            entry: Some(entry),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_doc_kind_name_reads_back() {
        for kind in [DocKind::Schematic, DocKind::Pcb, DocKind::Bom] {
            assert_eq!(DocKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(DocKind::parse("board"), None);
        assert_eq!(DocKind::parse(""), None);
        assert_eq!(DocKind::parse("Pcb"), None);
    }

    #[test]
    fn doc_kind_names_match_the_wire_tags() {
        for kind in [DocKind::Schematic, DocKind::Pcb, DocKind::Bom] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.as_str())
            );
        }
    }
}
