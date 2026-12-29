//! The sets of nonzero coefficients the Progressive decoder skips zeros with.

use ironrdp_graphics::coefficient_set::{CoefficientSet, set_bits, words};
use ironrdp_graphics::progressive::COEFFICIENTS_PER_COMPONENT;

// oracle: mutant a mask that drops or adds a position at the end of a range or of a word
#[test]
fn a_range_splits_into_the_words_that_hold_it() {
    for (start, end) in [(0, 1), (0, 64), (0, 65), (63, 64), (63, 65), (1023, 2046), (4015, 4096)] {
        let positions: Vec<usize> = words(start, end)
            .flat_map(|(word, mask)| set_bits(mask).map(move |bit| word * 64 + bit))
            .collect();
        assert_eq!(positions, (start..end).collect::<Vec<_>>());
    }
}

// oracle: mutant a window that misses its last position or its second word
#[test]
fn a_set_intersects_only_the_ranges_that_hold_one_of_its_positions() {
    for index in [0, 1, 63, 64, 100, 4095] {
        let mut set = CoefficientSet::EMPTY;
        set.insert(index);
        for start in 0..COEFFICIENTS_PER_COMPONENT {
            for count in [1, 9, 31, 33, 64] {
                if start + count <= COEFFICIENTS_PER_COMPONENT {
                    assert_eq!(
                        set.intersects(start, count),
                        (start..start + count).contains(&index),
                        "{index} in {count} positions from {start} on"
                    );
                }
            }
        }
    }
}
