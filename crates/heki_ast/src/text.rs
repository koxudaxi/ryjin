//! Text a report shows that names places of the source: their lines, their columns, and their
//! source text. A rule builds such text from [`Piece`]s, and the run renders it from the texts it
//! reads ([`Sources`]), so no report keeps a position or a piece of source text that an edit
//! could leave behind.

use crate::{LineIndex, Place, Span};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One piece of a [`Text`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Piece {
    Lit(String),
    /// The 1-based line where the place starts.
    Line(Place),
    /// The source text of the place.
    Excerpt(Place),
    /// The source text of the place on one line: each run of whitespace one space.
    OneLine(Place),
}

/// The texts a run reads, by path.
pub trait Sources {
    /// Calls `read` with the text of `path` and its lines; not at all when the run cannot read
    /// it.
    fn read(&self, path: &Path, read: &mut dyn FnMut(&str, &LineIndex));

    /// The 1-based line and byte column of `offset` in `path`; `(0, 0)` when the run cannot
    /// read it.
    fn position(&self, path: &Path, offset: u32) -> (u32, u32) {
        let mut at = (0, 0);
        self.read(path, &mut |_, lines| at = lines.line_col(offset));
        at
    }
}

/// The text of one file as [`Sources`]: no other file can be read.
pub struct OneFile<'a> {
    pub path: &'a Path,
    pub text: &'a str,
    pub lines: &'a LineIndex,
}

impl Sources for OneFile<'_> {
    fn read(&self, path: &Path, read: &mut dyn FnMut(&str, &LineIndex)) {
        if path == self.path {
            read(self.text, self.lines);
        }
    }
}

impl Piece {
    fn render_into(&self, sources: &dyn Sources, out: &mut String) {
        use std::fmt::Write as _;
        match self {
            Self::Lit(text) => out.push_str(text),
            Self::Line(p) => _ = write!(out, "{}", sources.position(&p.path, p.span.start).0),
            Self::Excerpt(p) | Self::OneLine(p) => sources.read(&p.path, &mut |text, _| {
                let excerpt =
                    (text.get(p.span.start as usize..p.span.end as usize)).unwrap_or_default();
                if matches!(self, Self::OneLine(_)) {
                    out.push_str(&excerpt.split_whitespace().collect::<Vec<_>>().join(" "));
                } else {
                    out.push_str(excerpt);
                }
            }),
        }
    }
}

/// Text that may name places ([`Piece`]). Text naming none is plain and reads as it is. Text
/// naming some reads as [`Self::render`] last rendered it: the run renders a report's texts
/// before anything reads them.
#[derive(Debug, Clone, Default)]
pub struct Text(Inner);

#[derive(Debug, Clone)]
enum Inner {
    Plain(String),
    Placed {
        /// Adjacent literals joined, none empty, and at least one place.
        pieces: Vec<Piece>,
        rendered: Option<String>,
    },
}

impl Default for Inner {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

/// [`Text`] of the parts given, one after another, each a [`Piece`], a [`Text`], or a string:
/// `text![format!("(line "), line, ")"]`.
#[macro_export]
macro_rules! text {
    ($($part:expr),* $(,)?) => {{
        let mut text = $crate::text::Text::default();
        $(text.append($crate::text::Text::from($part));)*
        text
    }};
}

impl Text {
    /// Appends `piece`.
    pub fn push(&mut self, piece: Piece) {
        match (piece, &mut self.0) {
            (Piece::Lit(lit), _) => self.push_str(&lit),
            (piece, Inner::Plain(plain)) => {
                let mut pieces = Vec::with_capacity(3);
                if !plain.is_empty() {
                    pieces.push(Piece::Lit(std::mem::take(plain)));
                }
                pieces.push(piece);
                self.0 = Inner::Placed {
                    pieces,
                    rendered: None,
                };
            }
            (piece, Inner::Placed { pieces, rendered }) => {
                pieces.push(piece);
                *rendered = None;
            }
        }
    }

    /// Appends the literal `lit`.
    pub fn push_str(&mut self, lit: &str) {
        match &mut self.0 {
            Inner::Plain(plain) => plain.push_str(lit),
            _ if lit.is_empty() => {}
            Inner::Placed { pieces, rendered } => {
                match pieces.last_mut() {
                    Some(Piece::Lit(last)) => last.push_str(lit),
                    _ => pieces.push(Piece::Lit(lit.to_owned())),
                }
                if let Some(rendered) = rendered {
                    rendered.push_str(lit);
                }
            }
        }
    }

    /// Appends `text`. Two rendered texts make a rendered one.
    pub fn append(&mut self, text: Self) {
        match text.0 {
            Inner::Plain(plain) => self.push_str(&plain),
            Inner::Placed { pieces, rendered } => {
                let before = rendered.and_then(|after| Some(self.rendered()?.to_owned() + &after));
                pieces.into_iter().for_each(|p| self.push(p));
                if let Inner::Placed { rendered, .. } = &mut self.0 {
                    *rendered = before;
                }
            }
        }
    }

    /// Renders the places of the text from `sources`.
    pub fn render(&mut self, sources: &dyn Sources) {
        if let Inner::Placed { pieces, rendered } = &mut self.0 {
            let mut out = String::new();
            for piece in pieces.iter() {
                piece.render_into(sources, &mut out);
            }
            *rendered = Some(out);
        }
    }

    /// Moves the places the text names in the file at `path` to where `to` puts them, and drops
    /// its rendering when one moves. None when `to` gives no place for one.
    pub fn relocate(&mut self, path: &Path, to: &dyn Fn(Span) -> Option<Span>) -> Option<()> {
        let Inner::Placed { pieces, rendered } = &mut self.0 else {
            return Some(());
        };
        for piece in pieces {
            if let Piece::Line(p) | Piece::Excerpt(p) | Piece::OneLine(p) = piece
                && p.path == path
            {
                let span = to(p.span)?;
                if span != p.span {
                    p.span = span;
                    *rendered = None;
                }
            }
        }
        Some(())
    }

    /// The text as last rendered.
    ///
    /// # Panics
    ///
    /// When the text names places and was never rendered: a run renders a report before it
    /// reads it.
    pub fn as_str(&self) -> &str {
        self.rendered()
            .expect("a text naming places is rendered before it is read")
    }

    fn rendered(&self) -> Option<&str> {
        match &self.0 {
            Inner::Plain(plain) => Some(plain),
            Inner::Placed { rendered, .. } => rendered.as_deref(),
        }
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self(Inner::Plain(text))
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self(Inner::Plain(text.to_owned()))
    }
}

impl From<&String> for Text {
    fn from(text: &String) -> Self {
        Self(Inner::Plain(text.clone()))
    }
}

impl From<Piece> for Text {
    fn from(piece: Piece) -> Self {
        let mut text = Self::default();
        text.push(piece);
        text
    }
}

impl std::ops::Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

/// [`Text`] that names places only by their source text, never by their lines: what a report is
/// about, which keys its baseline entry and its fingerprint. An edit elsewhere in the file moves
/// its places and leaves it reading the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyText(Text);

/// [`KeyText`] of the parts given, one after another, each a [`KeyText`] or a string.
#[macro_export]
macro_rules! key_text {
    ($($part:expr),* $(,)?) => {{
        let mut text = $crate::text::KeyText::default();
        $(text.append($crate::text::KeyText::from($part));)*
        text
    }};
}

impl KeyText {
    /// The source text of `place`.
    pub fn excerpt(place: Place) -> Self {
        Self(Piece::Excerpt(place).into())
    }

    /// The source text of `place` on one line, as [`Piece::OneLine`] gives it.
    pub fn one_line(place: Place) -> Self {
        Self(Piece::OneLine(place).into())
    }

    /// [`Text::append`].
    pub fn append(&mut self, text: Self) {
        self.0.append(text.0);
    }

    /// [`Text::render`].
    pub fn render(&mut self, sources: &dyn Sources) {
        self.0.render(sources);
    }

    /// [`Text::relocate`].
    pub fn relocate(&mut self, path: &Path, to: &dyn Fn(Span) -> Option<Span>) -> Option<()> {
        self.0.relocate(path, to)
    }
}

impl From<String> for KeyText {
    fn from(text: String) -> Self {
        Self(text.into())
    }
}

impl From<&str> for KeyText {
    fn from(text: &str) -> Self {
        Self(text.into())
    }
}

impl From<KeyText> for Text {
    fn from(text: KeyText) -> Self {
        text.0
    }
}

impl std::ops::Deref for KeyText {
    type Target = Text;

    fn deref(&self) -> &Text {
        &self.0
    }
}

impl PartialEq<&str> for KeyText {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl Serialize for KeyText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for KeyText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Text::deserialize(deserializer).map(Self)
    }
}

/// Rendered texts are equal when they read the same, as two strings are. A text not rendered
/// yet is equal to another when their pieces are: never to a plain text, which names no place.
impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (
                Inner::Placed {
                    pieces: a,
                    rendered: r,
                },
                Inner::Placed {
                    pieces: b,
                    rendered: s,
                },
            ) if r.is_none() || s.is_none() => a == b,
            _ => self.rendered() == other.rendered(),
        }
    }
}

impl Eq for Text {}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// Reports write the text as rendered.
impl Serialize for Text {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Text read back from a report is plain.
impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// [`Text`] as the cache keeps it: its pieces, and the text they rendered to when they were,
/// so that a report read back reads as it was written and its places can be rendered again.
pub mod stored {
    use super::{Inner, Piece, Text};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// The form of a [`Text`] in the cache.
    #[derive(Serialize, Deserialize)]
    pub enum StoredText {
        Plain(String),
        Placed(Vec<Piece>, Option<String>),
    }

    fn stored(text: &Text) -> StoredText {
        match &text.0 {
            Inner::Plain(plain) => StoredText::Plain(plain.clone()),
            Inner::Placed { pieces, rendered } => {
                StoredText::Placed(pieces.clone(), rendered.clone())
            }
        }
    }

    fn restored(stored: StoredText) -> Text {
        match stored {
            StoredText::Plain(plain) => Text::from(plain),
            StoredText::Placed(pieces, rendered) => Text(Inner::Placed { pieces, rendered }),
        }
    }

    /// # Errors
    ///
    /// The serializer's.
    pub fn serialize<S: Serializer>(text: &Text, serializer: S) -> Result<S::Ok, S::Error> {
        stored(text).serialize(serializer)
    }

    /// # Errors
    ///
    /// The deserializer's.
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Text, D::Error> {
        StoredText::deserialize(deserializer).map(restored)
    }

    /// A [`KeyText`](super::KeyText), as the cache keeps it.
    pub mod key {
        use super::super::KeyText;
        use serde::{Deserializer, Serializer};

        /// # Errors
        ///
        /// The serializer's.
        pub fn serialize<S: Serializer>(text: &KeyText, serializer: S) -> Result<S::Ok, S::Error> {
            super::serialize(&text.0, serializer)
        }

        /// # Errors
        ///
        /// The deserializer's.
        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<KeyText, D::Error> {
            super::deserialize(deserializer).map(KeyText)
        }
    }

    /// An `Option` of [`Text`], as the cache keeps it.
    pub mod option {
        use super::{StoredText, Text, restored, stored};
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        /// # Errors
        ///
        /// The serializer's.
        pub fn serialize<S: Serializer>(
            text: &Option<Text>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            text.as_ref().map(stored).serialize(serializer)
        }

        /// # Errors
        ///
        /// The deserializer's.
        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Text>, D::Error> {
            Ok(Option::<StoredText>::deserialize(deserializer)?.map(restored))
        }
    }
}
