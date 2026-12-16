//! A replay bundle stores query vectors as JSON numbers and checks each run's input fingerprint when it is read
//! back, so a vector must parse to exactly the bits it was written from.

use sqlly_retrieval::SearchInput;

#[test]
fn vector_inputs_keep_their_fingerprint_through_json() {
    // Embedding values arrive as f32 and are widened to f64, which prints with many digits.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let vector: Vec<f64> = (0..2_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            f64::from(((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5) * 0.3
        })
        .collect();
    let input = SearchInput::Vector(vector);
    let json = serde_json::to_string(&input).unwrap();
    let back: SearchInput = serde_json::from_str(&json).unwrap();
    assert_eq!(back, input);
    assert_eq!(back.fingerprint().unwrap(), input.fingerprint().unwrap());
}
