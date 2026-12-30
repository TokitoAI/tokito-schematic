//! Shared schematic identity helpers.

use crate::layout::canvas::Sym;

pub fn next_refdes(symbols: &[Sym], prefix: &str) -> String {
    crate::ops::refdes::next_free(prefix, symbols.iter().map(|s| s.ref_des.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Pos2;

    #[test]
    fn next_refdes_is_the_doc_ops_rule() {
        let symbols: Vec<Sym> = ["R1", "R5", "C9"]
            .iter()
            .map(|reference| {
                Sym::new_placed(
                    reference.to_string(),
                    None,
                    String::new(),
                    Pos2::ZERO,
                    Vec::new(),
                    Vec::new(),
                )
            })
            .collect();
        assert_eq!(next_refdes(&symbols, "R"), "R6");
        assert_eq!(
            next_refdes(&symbols, "R"),
            crate::ops::refdes::next_free("R", ["R1", "R5", "C9"].into_iter())
        );
        assert_eq!(next_refdes(&symbols, "L"), "L1");
    }
}
