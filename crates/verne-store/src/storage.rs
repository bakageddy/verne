//! Owned or borrowed storage for the arrays inside a structure.
//!
//! Structures that are built in memory and later read back from a mapped index (the address
//! index, the string table) take a [`Storage`] parameter instead of holding `Vec`s directly.
//! With [`Owned`] every array is a `Vec<T>`; with [`Borrowed<'a>`] it is a `&'a [T]` borrowed
//! from wherever the bytes live (an index file mapping, or an owned structure via its `view`).
//! The code that reads the structure is written once, over `AsRef<[T]>`, and nothing is copied
//! to go from one form to the other.

use std::fmt::Debug;
use std::marker::PhantomData;

/// Element types a [`Storage`] array can hold.
pub trait Item: Copy + Debug + Send + Sync + 'static {}
impl<T: Copy + Debug + Send + Sync + 'static> Item for T {}

/// How the arrays of a structure are held. See the module doc.
pub trait Storage: Copy + Debug + Send + Sync {
    /// An array of `T`.
    type Arr<T: Item>: AsRef<[T]> + Clone + Debug + Send + Sync;
}

/// Arrays are `Vec<T>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Owned;

impl Storage for Owned {
    type Arr<T: Item> = Vec<T>;
}

/// Arrays are slices borrowed for `'a`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Borrowed<'a>(PhantomData<&'a ()>);

impl<'a> Storage for Borrowed<'a> {
    type Arr<T: Item> = &'a [T];
}
