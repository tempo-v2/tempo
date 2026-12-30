// One taxonomy for published trend facts and the game practice projection.
// Changes to this list require rebuilding the persisted family mapping.
pub(crate) const FAMILIES: &[(&str, &str)] = &[
    ("Mate in 1", "Mate"),
    ("Mate in 2", "Mate"),
    ("Mate", "Mate"),
    ("Fork", "Fork"),
    ("Bishop fork", "Fork"),
    ("Knight fork", "Fork"),
    ("Rook fork", "Fork"),
    ("Queen fork", "Fork"),
    ("Pawn fork", "Fork"),
    ("King fork", "Fork"),
    ("Pin", "Pin"),
    ("Skewer", "Skewer"),
    ("Discovered attack", "Discovered attack"),
    ("Discovered check", "Discovered check"),
    ("Winning exchange", "Winning exchange"),
    ("Hanging piece", "Hanging piece"),
];

pub(crate) fn family(label: &str) -> &'static str {
    FAMILIES
        .iter()
        .find_map(|&(motif, family)| (motif == label).then_some(family))
        .unwrap_or("Unclassified")
}
