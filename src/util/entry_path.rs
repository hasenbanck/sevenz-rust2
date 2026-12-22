use std::path::{Component, Path, PathBuf};

/// Validates an untrusted archive entry name and returns it as a relative path with at
/// least one component.
///
/// Both `/` and `\` are treated as separators on every platform. A `..`, root or prefix
/// component is rejected, and so is a name without a normal component, as it names the
/// destination itself.
///
/// With `windows` set, a component is also rejected when Windows would resolve it to a
/// path other than its plain text: a colon (drive prefix or alternate data stream), a
/// trailing dot or space (trimmed by Win32) or a reserved device name.
pub(crate) fn entry_relative_path(entry_name: &str, windows: bool) -> Result<PathBuf, String> {
    let unsafe_path = || format!("unsafe entry path escapes destination: {entry_name}");
    let normalized = entry_name.replace('\\', "/");
    let mut result = PathBuf::new();
    for component in Path::new(&normalized).components() {
        match component {
            Component::Normal(part) => {
                // `PathBuf::push` replaces the whole path with a component that carries
                // its own root or prefix.
                let mut parts = Path::new(part).components();
                let plain = matches!(
                    (parts.next(), parts.next()),
                    (Some(Component::Normal(_)), None)
                );
                let part_str = part.to_str().ok_or_else(unsafe_path)?;
                if !plain || (windows && !is_portable_windows_component(part_str)) {
                    return Err(unsafe_path());
                }
                result.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(unsafe_path());
            }
        }
    }
    if result.as_os_str().is_empty() {
        return Err(format!(
            "entry path names the destination itself: {entry_name}"
        ));
    }
    Ok(result)
}

/// Returns whether the entry name has no component other than `.`, so that it names the
/// destination itself.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn names_destination(entry_name: &str) -> bool {
    let normalized = entry_name.replace('\\', "/");
    Path::new(&normalized)
        .components()
        .all(|component| component == Component::CurDir)
}

/// Returns whether Windows resolves the path component to a file of the same name.
fn is_portable_windows_component(part: &str) -> bool {
    if part.contains(':') || part.ends_with('.') || part.ends_with(' ') {
        return false;
    }
    // Windows maps a device name to the device, even with an extension or trailing
    // spaces before it.
    let base = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    !is_reserved_device_name(base)
}

fn is_reserved_device_name(base: &str) -> bool {
    const NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if NAMES.iter().any(|name| base.eq_ignore_ascii_case(name)) {
        return true;
    }
    let mut chars = base.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && chars.next().is_none()
        && matches!(digit, Some('0'..='9' | '\u{B9}' | '\u{B2}' | '\u{B3}'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(entry_name: &str, windows: bool) -> bool {
        entry_relative_path(entry_name, windows).is_err()
    }

    #[test]
    fn traversal_and_empty_names_are_rejected_on_every_platform() {
        for windows in [false, true] {
            for name in [
                "",
                ".",
                "./",
                "./.",
                "../x",
                "a/../../x",
                "/x",
                "a\\..\\..\\x",
            ] {
                assert!(rejected(name, windows), "{name:?} windows={windows}");
            }
        }
    }

    #[test]
    fn drive_prefix_in_any_component_is_rejected_on_windows() {
        for name in ["a/C:pwned.txt", "a\\D:pwned.txt", "a/C:", "a/z:/x", "C:x"] {
            assert!(rejected(name, true), "{name:?}");
        }
    }

    #[test]
    fn alternate_data_streams_are_rejected_on_windows() {
        for name in ["x:stream", "a/x::$DATA", "d::$INDEX_ALLOCATION/x"] {
            assert!(rejected(name, true), "{name:?}");
        }
    }

    #[test]
    fn reserved_device_names_are_rejected_on_windows() {
        for name in [
            "CON",
            "a/con.txt",
            "nul .txt",
            "Aux.tar.gz",
            "PRN",
            "COM0",
            "com1",
            "LPT9.log",
            "COM\u{B9}",
            "lpt\u{B3}.txt",
            "CONIN$",
            "conout$.txt",
            "nul/x",
        ] {
            assert!(rejected(name, true), "{name:?}");
        }
    }

    #[test]
    fn trailing_dots_and_spaces_are_rejected_on_windows() {
        for name in ["a/b.", "a/b ", ".. ", "...", "a/.../x", "b.. /x"] {
            assert!(rejected(name, true), "{name:?}");
        }
    }

    #[test]
    fn ordinary_names_are_accepted_on_windows() {
        for name in [
            "a/b/c.txt",
            "console.txt",
            "COM10",
            "nul_file",
            "connection/con_x",
            ".hidden",
            "a/.b",
            "conin",
            "file.tar.gz",
        ] {
            assert!(!rejected(name, true), "{name:?}");
        }
    }

    // A Windows host parses `C:` and `x:` as drive prefixes, whatever the `windows` flag says.
    #[cfg(not(windows))]
    #[test]
    fn windows_only_names_are_accepted_on_unix() {
        for name in [
            "a/C:pwned.txt",
            "x:stream",
            "CON",
            "a/b.",
            "a/b ",
            "...",
            "logs/2026-12-11T10:00:00.log",
        ] {
            assert!(!rejected(name, false), "{name:?}");
        }
    }

    #[test]
    fn current_dir_components_are_dropped() {
        let path = entry_relative_path("./a/./b\\c.txt", false).unwrap();
        assert_eq!(path, Path::new("a").join("b").join("c.txt"));
    }
}
