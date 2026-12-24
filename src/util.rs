#[cfg(all(
    feature = "compress",
    feature = "util",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub(crate) mod compress;
#[cfg(all(
    feature = "util",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub(crate) mod decompress;
mod entry_path;
pub(crate) mod limits;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) mod wasm;
