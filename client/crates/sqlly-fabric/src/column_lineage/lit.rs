//! A text that remembers which literals of the file it was put together
//! from, so that a name in it can be tied to the place it is written.

use std::ops::Deref;

use super::mentions::Extent;

/// One piece of a text and the token it came from.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bit {
    /// Character of the text where the piece starts.
    pub from: u32,
    /// First and last line of the token.
    pub line: u32,
    pub end: u32,
    /// The token's position in its cell; tells two tokens of a line apart.
    pub site: u32,
    /// The text is what the file says, character for character.
    pub plain: bool,
    /// Where it stands when its lines are not lines of the file.
    pub fixed: Option<Extent>,
}

/// Two are equal when they read the same, wherever they were written.
#[derive(Clone, Debug, Default)]
pub struct Lit {
    text: String,
    bits: Vec<Bit>,
}

/// Pieces kept for one text; the rest counts as part of the last one.
const MAX_BITS: usize = 512;

impl Lit {
    pub fn at(text: String, bit: Bit) -> Self {
        Self {
            text,
            bits: vec![bit],
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn bits(&self) -> &[Bit] {
        &self.bits
    }

    pub fn move_bits(&mut self, f: impl Fn(&mut Bit)) {
        self.bits.iter_mut().for_each(f);
    }

    pub fn push(&mut self, more: &Lit) {
        let from = if self.text.is_ascii() {
            self.text.len()
        } else {
            self.text.chars().count()
        } as u32;
        self.text.push_str(&more.text);
        let room = MAX_BITS.saturating_sub(self.bits.len());
        self.bits.extend(more.bits.iter().take(room).map(|b| Bit {
            from: b.from + from,
            ..*b
        }));
    }

    /// The same places under a text that reads a little different.
    pub fn respelled(&self, text: String) -> Self {
        let bits = self.bits.iter().map(|b| Bit { plain: false, ..*b });
        Self {
            text,
            bits: bits.collect(),
        }
    }
}

impl Deref for Lit {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl PartialEq for Lit {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}
impl Eq for Lit {}

impl PartialEq<str> for Lit {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}
impl PartialEq<&str> for Lit {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PartialEq<String> for Lit {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

impl From<String> for Lit {
    fn from(text: String) -> Self {
        Self {
            text,
            bits: Vec::new(),
        }
    }
}
impl From<&str> for Lit {
    fn from(text: &str) -> Self {
        text.to_string().into()
    }
}

impl From<&Lit> for String {
    fn from(lit: &Lit) -> Self {
        lit.text.clone()
    }
}

impl From<Lit> for String {
    fn from(lit: Lit) -> Self {
        lit.text
    }
}

impl std::fmt::Display for Lit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
