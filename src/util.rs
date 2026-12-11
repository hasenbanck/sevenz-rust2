#[cfg(all(feature = "compress", feature = "util", not(target_arch = "wasm32")))]
pub(crate) mod compress;
#[cfg(all(feature = "util", not(target_arch = "wasm32")))]
pub(crate) mod decompress;
mod entry_path;
pub(crate) mod limits;

#[cfg(target_arch = "wasm32")]
pub(crate) mod wasm;
