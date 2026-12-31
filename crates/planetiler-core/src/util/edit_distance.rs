//! Port of `util/EditDistance.java`: finds similar strings, to suggest what a typo was meant to be.

/// Returns the entry in `candidates` closest to `input`, or `None` if none is close enough to be a likely typo.
pub fn closest<'a>(input: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    // allow about one typo per 4 characters, so short words don't match everything
    let max_distance = 1.max(input.chars().count() / 4);
    candidates
        .into_iter()
        .map(|candidate| (edit_distance(input, candidate), candidate))
        .filter(|(distance, _)| *distance <= max_distance)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Returns the number of insertions, deletions, substitutions and swaps of two adjacent characters that turn `a` into
/// `b` (optimal string alignment distance).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut before_previous = vec![0; b.len() + 1];
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        current[0] = i;
        for j in 1..=b.len() {
            let substitution = previous[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            current[j] = substitution.min(previous[j].min(current[j - 1]) + 1);
            // swapped letters are a common typo ("memroy" for "memory")
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                current[j] = current[j].min(before_previous[j - 2] + 1);
            }
        }
        std::mem::swap(&mut before_previous, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        for (a, b, distance) in
            [("", "", 0), ("a", "", 1), ("maxzom", "maxzoom", 1), ("memroy", "memory", 1), ("abc", "xyz", 3)]
        {
            assert_eq!(distance, edit_distance(a, b), "{a} {b}");
            assert_eq!(distance, edit_distance(b, a), "{b} {a}");
        }
    }

    #[test]
    fn closest_match() {
        assert_eq!(Some("maxzoom"), closest("maxzom", ["minzoom", "maxzoom", "area"]));
        assert_eq!(None, closest("x", ["area", "force"]));
        assert_eq!(None, closest("something_else", ["area", "force"]));
    }
}
