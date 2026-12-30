use crate::ops::op::{Document, Op};
use std::collections::BTreeSet;
use std::mem::{discriminant, Discriminant};

/// What a set of local changes touches: a whole object (put, delete) or one
/// register of one. A replica uses it to leave out remote ops that a local
/// change already decides.
pub struct Touched<D: Document> {
    objects: BTreeSet<D::Key>,
    registers: Vec<(D::Key, Discriminant<D::Reg>)>,
}

// By hand: a derive would demand `D: Default`.
impl<D: Document> Default for Touched<D> {
    fn default() -> Self {
        Self {
            objects: BTreeSet::new(),
            registers: Vec::new(),
        }
    }
}

impl<D: Document> Touched<D> {
    pub fn add(&mut self, op: &Op<D>) {
        match op {
            Op::Put { key, .. } | Op::Delete { key, .. } => {
                self.objects.insert(key.clone());
            }
            Op::Set { key, reg, .. } => {
                self.registers.push((key.clone(), discriminant(reg)));
            }
        }
    }

    /// Whether `op` writes something this set already touched: its object
    /// whole, the same register, or (for a put or delete) any register of
    /// its object.
    pub fn covers(&self, op: &Op<D>) -> bool {
        if self.objects.contains(op.key()) {
            return true;
        }
        match op {
            Op::Set { key, reg, .. } => self
                .registers
                .iter()
                .any(|(k, d)| k == key && *d == discriminant(reg)),
            Op::Put { key, .. } | Op::Delete { key, .. } => {
                self.registers.iter().any(|(k, _)| k == key)
            }
        }
    }
}
