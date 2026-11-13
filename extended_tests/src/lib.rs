#![deny(warnings, clippy::all, clippy::pedantic)]

use saa as _;

#[cfg(test)]
mod oom;

#[cfg(test)]
pub(crate) static SERIALIZER: std::sync::Mutex<()> = std::sync::Mutex::new(());
