// SQLLY patch, in a file of its own so that SQLLY's tests can include it.
// Upstream looks at names with one dot only, so `.a.yml` came back
// as `.a.yml.yml` and `a.b.csv` as `a.b.csv.csv`. With more dots the last part
// has to be the same extension again, and `r.1.2.2` is left alone.
pub(crate) fn has_repeated_extension(name: &[u8]) -> bool {
    match name.split(|&b| b == b'.').collect::<Vec<_>>().as_slice() {
        [_, second, third] => second.starts_with(third),
        [_, _, .., second, third] => {
            second == third && third.iter().any(|b| b.is_ascii_alphabetic())
        }
        _ => false,
    }
}
