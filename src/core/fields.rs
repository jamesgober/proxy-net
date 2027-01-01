//! A reusable list of header fields: one buffer for the names, one for
//! the values, and a span per field.

use alloc::string::String;
use alloc::vec::Vec;

/// An ordered list of fields, kept in buffers that are reused from one
/// exchange to the next ([`clear`](FieldList::clear) keeps the capacity).
/// Names are stored in lowercase.
///
/// ```
/// use proxy_net::core::FieldList;
/// let mut f = FieldList::new();
/// f.push("Accept", b"text/html");
/// f.push("x-a", b"1");
/// f.push("X-A", b"2");
/// assert_eq!(f.get_all("x-a").collect::<Vec<_>>(), [&b"1"[..], b"2"]);
/// f.remove("x-a");
/// assert_eq!(f.iter().collect::<Vec<_>>(), [("accept", &b"text/html"[..])]);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldList {
    names: String,
    values: Vec<u8>,
    spans: Vec<Span>,
}

/// Where a field's name and value are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    name: (u32, u32),
    value: (u32, u32),
}

impl FieldList {
    /// An empty list.
    pub fn new() -> FieldList {
        FieldList::default()
    }

    /// Removes every field and keeps the buffers.
    pub fn clear(&mut self) {
        self.names.clear();
        self.values.clear();
        self.spans.clear();
    }

    /// Adds a field at the end; the name is stored in lowercase.
    pub fn push(&mut self, name: &str, value: &[u8]) {
        let start = self.values.len();
        self.values.extend_from_slice(value);
        self.add(name, start);
    }

    /// Adds the name of the field whose value was written from `start` on.
    fn add(&mut self, name: &str, start: usize) {
        let at = self.names.len();
        self.names.push_str(name);
        if let Some(new) = self.names.get_mut(at..) {
            new.make_ascii_lowercase();
        }
        self.spans.push(Span {
            name: (at as u32, self.names.len() as u32),
            value: (start as u32, self.values.len() as u32),
        });
    }

    /// Adds a field at the end whose value `write` appends to the buffer it
    /// is given, so a value built from parts needs no buffer of its own.
    /// `write` only appends; a `write` that removes bytes before its own
    /// adds no field, and takes the fields it cut with it.
    ///
    /// ```
    /// let mut f = proxy_net::core::FieldList::new();
    /// f.push_with("Via", |v| v.extend_from_slice(b"1.1 edge"));
    /// assert_eq!(f.get("via"), Some(&b"1.1 edge"[..]));
    /// ```
    pub fn push_with(&mut self, name: &str, write: impl FnOnce(&mut Vec<u8>)) {
        let start = self.values.len();
        write(&mut self.values);
        let end = self.values.len();
        if end < start {
            // Never a field with another value than it was given.
            self.spans.retain(|s| s.value.1 as usize <= end);
            return;
        }
        self.add(name, start);
    }

    /// Removes every field named `name` (any case).
    pub fn remove(&mut self, name: &str) {
        let names = &self.names;
        self.spans
            .retain(|s| !text(names, s.name).eq_ignore_ascii_case(name));
    }

    /// Replaces every field named `name` with one holding `value`, at the end.
    pub fn set(&mut self, name: &str, value: &[u8]) {
        self.remove(name);
        self.push(name, value);
    }

    /// The fields in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.spans.iter().map(|s| {
            let value = self.values.get(s.value.0 as usize..s.value.1 as usize);
            (text(&self.names, s.name), value.unwrap_or_default())
        })
    }

    /// The values of every field named `name` (any case), in order.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    /// The first value of `name`.
    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    /// Bytes of capacity held by the list's buffers.
    #[cfg(feature = "client")]
    pub(crate) fn capacity(&self) -> usize {
        self.names.capacity()
            + self.values.capacity()
            + self.spans.capacity() * core::mem::size_of::<Span>()
    }

    /// The number of fields.
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// True when there are no fields.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
}

/// The part of `names` at `at`; a span is always on character boundaries.
fn text(names: &str, at: (u32, u32)) -> &str {
    names.get(at.0 as usize..at.1 as usize).unwrap_or_default()
}

/// Header fields that [`request_fields`](crate::core::request_fields) and
/// [`response_fields`](crate::core::response_fields) read in place: a slice,
/// an array, or a `Vec` of pairs, a [`FieldList`], or a type of your own over
/// any iterator.
///
/// ```
/// use proxy_net::core::FieldSource;
/// struct Head<'a>(&'a str);
/// impl FieldSource for Head<'_> {
///     fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
///         let pairs = self.0.lines().filter_map(|l| l.split_once(": "));
///         pairs.map(|(name, value)| (name, value.as_bytes()))
///     }
/// }
/// assert_eq!(Head("a: 1\nb: 2").fields().count(), 2);
/// ```
pub trait FieldSource {
    /// The fields in order, names as received. Called more than once for a
    /// message; every call gives the same fields.
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_;
}

impl<const N: usize> FieldSource for [(&str, &[u8]); N] {
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.iter().map(|&(n, v)| (n, v))
    }
}

impl FieldSource for [(&str, &[u8])] {
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.iter().map(|&(n, v)| (n, v))
    }
}

impl FieldSource for Vec<(&str, &[u8])> {
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.iter().map(|&(n, v)| (n, v))
    }
}

impl FieldSource for FieldList {
    fn fields(&self) -> impl Iterator<Item = (&str, &[u8])> + '_ {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_field_list_operations() {
        let mut f = FieldList::new();
        assert!(f.is_empty());
        f.push("A", b"1");
        f.push("b", b"2");
        f.set("a", b"3");
        assert_eq!(f.len(), 2);
        assert_eq!(
            f.iter().collect::<Vec<_>>(),
            [("b", &b"2"[..]), ("a", &b"3"[..])]
        );
        assert_eq!(f.get("A"), Some(&b"3"[..]));
        assert_eq!(f.get("c"), None);
        f.clear();
        assert!(f.is_empty());
        f.push("x", b"");
        assert_eq!(f.get("x"), Some(&b""[..]));
        f.push_with("Y", |v| v.extend_from_slice(b"12"));
        assert_eq!(f.get("y"), Some(&b"12"[..]));
        assert_eq!(f.fields().count(), 2);
    }

    #[test]
    fn test_a_writer_that_cuts_other_values_leaves_none_of_them_changed() {
        let mut f = FieldList::new();
        f.push("a", b"1");
        f.push("b", b"234");
        f.push_with("c", |v| v.truncate(2));
        assert_eq!(f.iter().collect::<Vec<_>>(), [("a", &b"1"[..])]);
        f.push("D", b"5");
        assert_eq!(f.get("d"), Some(&b"5"[..]));
        assert_eq!(f.len(), 2);
    }
}
