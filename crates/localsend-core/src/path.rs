//! Safe handling of peer-supplied file names.
//!
//! LocalSend allows `/` in `fileName` for directory transfers. Everything else
//! is hostile input: absolute paths, `..`, NULs, control characters, drive
//! prefixes and platform-reserved names.

use std::{
    fs::OpenOptions,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use crate::Error;

/// Maximum path depth accepted from a peer.
pub const MAX_DEPTH: usize = 32;
/// Maximum length of a single path segment in bytes.
pub const MAX_SEGMENT_BYTES: usize = 255;

/// Validate and normalize a peer-supplied relative file name.
///
/// Returns a relative path with no `.`/`..`/empty components. Absolute paths,
/// backslashes, drive prefixes, NULs and control characters are rejected.
pub fn sanitize_relative(name: &str) -> Result<PathBuf, Error> {
    if name.is_empty() {
        return Err(Error::InvalidPath("empty file name".into()));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(Error::InvalidPath(name.into()));
    }
    if name.contains('\0') {
        return Err(Error::InvalidPath(name.into()));
    }
    if name.len() >= 2 && name.as_bytes()[1] == b':' && name.as_bytes()[0].is_ascii_alphabetic() {
        return Err(Error::InvalidPath(name.into()));
    }
    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for segment in name.split('/') {
        depth += 1;
        if depth > MAX_DEPTH {
            return Err(Error::InvalidPath(format!("path too deep: {name}")));
        }
        out.push(sanitize_segment(segment)?);
    }
    Ok(out)
}

/// Sanitize a single path segment.
pub fn sanitize_segment(segment: &str) -> Result<String, Error> {
    if segment.is_empty() || segment == "." || segment == ".." {
        return Err(Error::InvalidPath(segment.into()));
    }
    if segment.contains(['\\', '\0', '/']) {
        return Err(Error::InvalidPath(segment.into()));
    }
    if segment.chars().any(char::is_control) || contains_bidi_control(segment) {
        return Err(Error::InvalidPath(segment.into()));
    }
    // Portable across the platforms we build for: no trailing dots/spaces.
    let trimmed = segment.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return Err(Error::InvalidPath(segment.into()));
    }
    let trimmed = trimmed.replace(':', "_");
    let mut value = if is_reserved(&trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed
    };
    truncate_utf8(&mut value, MAX_SEGMENT_BYTES);
    Ok(value)
}

fn contains_bidi_control(value: &str) -> bool {
    value.chars().any(|c| {
        matches!(
            c,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
    })
}

fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

fn truncate_utf8(value: &mut String, max: usize) {
    if value.len() <= max {
        return;
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

/// Create `root/rel_parent` one component at a time, refusing symlinked
/// components. Returns the created directory.
pub fn ensure_parent(root: &Path, rel: &Path) -> Result<PathBuf, Error> {
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::InvalidPath(format!(
                "download root is a symlink: {}",
                root.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(Error::InvalidPath(format!(
                "download root is not a directory: {}",
                root.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {
            std::fs::create_dir_all(root)?;
        }
        Err(e) => return Err(e.into()),
    }
    let mut current = root.to_path_buf();
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err(Error::InvalidPath(rel.display().to_string()));
        };
        current.push(name);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::InvalidPath(format!(
                    "symlink in download path: {}",
                    current.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(Error::InvalidPath(format!(
                    "not a directory: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => match std::fs::create_dir(&current) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    // Parallel uploads may create the same directory.
                    let meta = std::fs::symlink_metadata(&current)?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::InvalidPath(format!(
                            "not a directory: {}",
                            current.display()
                        )));
                    }
                }
                Err(e) => return Err(e.into()),
            },
            Err(e) => return Err(e.into()),
        }
    }
    Ok(current)
}

/// Temporary sibling path used while a file is being written.
///
/// A fixed-length name keeps the peer's 255-byte limit usable (`NAME_MAX`).
pub fn temp_path(dir: &Path, _rel: &Path) -> Result<PathBuf, Error> {
    Ok(dir.join(format!(".localsend-{}.part", uuid::Uuid::new_v4())))
}

/// Atomically reserve the final path (never overwriting an existing file) and
/// return it. The caller renames the completed temp file onto this path.
pub fn reserve(dir: &Path, rel: &Path) -> Result<PathBuf, Error> {
    let name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::InvalidPath(rel.display().to_string()))?;
    for counter in 1..=10_000u32 {
        let candidate = if counter == 1 {
            name.to_owned()
        } else {
            with_count(name, counter)
        };
        let path = dir.join(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::InvalidPath(format!(
        "too many collisions for {name}"
    )))
}

/// `name (2).ext`, preserving the extension's case and hidden-file names.
pub fn with_count(name: &str, counter: u32) -> String {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !stem.is_empty() => format!("{stem} ({counter}).{ext}"),
        _ => format!("{name} ({counter})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for bad in [
            "../etc/passwd",
            "/etc/passwd",
            "a/../../b",
            "C:/x",
            "a\\b",
            "a\0b",
            "",
        ] {
            assert!(sanitize_relative(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn colon_is_replaced_not_rejected() {
        assert_eq!(
            sanitize_segment("Meeting 10:30.txt").unwrap(),
            "Meeting 10_30.txt"
        );
    }

    #[test]
    fn accepts_nested_relative_paths() {
        assert_eq!(
            sanitize_relative("project/src/main.rs").unwrap(),
            PathBuf::from("project/src/main.rs")
        );
        assert!(sanitize_relative("a//b").is_err());
    }

    #[test]
    fn rewrites_reserved_names() {
        assert_eq!(sanitize_segment("CON.txt").unwrap(), "_CON.txt");
        assert_eq!(sanitize_segment("com1").unwrap(), "_com1");
        assert_eq!(sanitize_segment("console").unwrap(), "console");
    }

    #[test]
    fn trims_trailing_dots_and_spaces() {
        assert_eq!(sanitize_segment("name. ").unwrap(), "name");
        assert!(sanitize_segment("...").is_err());
    }

    #[test]
    fn truncates_on_char_boundary() {
        let long = "é".repeat(200);
        let out = sanitize_segment(&long).unwrap();
        assert!(out.len() <= MAX_SEGMENT_BYTES);
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn counter_preserves_extension_case_and_hidden_files() {
        assert_eq!(with_count("Photo.JPG", 2), "Photo (2).JPG");
        assert_eq!(with_count(".bashrc", 2), ".bashrc (2)");
        assert_eq!(with_count("archive.tar.gz", 2), "archive.tar (2).gz");
    }

    #[test]
    fn reserve_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"one").unwrap();
        let reserved = reserve(dir.path(), Path::new("a.txt")).unwrap();
        assert_eq!(reserved.file_name().unwrap(), "a (2).txt");
        std::fs::write(dir.path().join("a (2).txt"), b"two").unwrap();
        let reserved = reserve(dir.path(), Path::new("a.txt")).unwrap();
        assert_eq!(reserved.file_name().unwrap(), "a (3).txt");
    }

    #[test]
    fn ensure_parent_refuses_symlinks() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            assert!(ensure_parent(dir.path(), Path::new("link/evil.txt")).is_err());
        }
    }
}
