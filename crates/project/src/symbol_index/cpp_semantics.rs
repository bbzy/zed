//! Optional semantic lookup on the project host. The input is the open buffer,
//! including unsaved headers, with the host toolchain's default include paths.
use clang_sys::*;
use std::{
    ffi::{CStr, CString},
    ops::Range,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, OnceLock},
};

pub(super) struct Target {
    pub path: PathBuf,
    pub text: String,
    pub range: Range<usize>,
}

struct Toolchain {
    library: Arc<SharedLibrary>,
    arguments: Vec<CString>,
}

fn toolchain() -> Option<&'static Toolchain> {
    static TOOLCHAIN: OnceLock<Option<Toolchain>> = OnceLock::new();
    TOOLCHAIN
        .get_or_init(|| {
            let library = Arc::new(load_manually().ok()?);
            library.functions.clang_getFileContents?;
            let clang = support::Clang::find(None, &[])?;
            let mut arguments = [
                "-std=c++20",
                "-ferror-limit=0",
                "-Wno-everything",
                "-fno-implicit-modules",
            ]
            .into_iter()
            .map(|flag| CString::new(flag).unwrap())
            .collect::<Vec<_>>();
            for path in clang.cpp_search_paths.unwrap_or_default() {
                let flag = if path.ends_with("Frameworks") {
                    "-iframework"
                } else {
                    "-isystem"
                };
                arguments.push(CString::new(flag).unwrap());
                arguments.push(CString::new(path.as_os_str().as_encoded_bytes()).ok()?);
            }
            Some(Toolchain { library, arguments })
        })
        .as_ref()
}

fn identifier(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

pub(super) fn token(text: &str, offset: usize) -> Option<(Range<usize>, &str)> {
    let (left, right) = text.split_at_checked(offset)?;
    let first = right.chars().next()?;
    if matches!(first, '(' | '[') {
        return Some((offset..offset + 1, &text[offset..offset + 1]));
    }
    if !identifier(first) {
        return None;
    }
    let start = left.trim_end_matches(identifier).len();
    let end = offset + right.len() - right.trim_start_matches(identifier).len();
    Some((start..end, &text[start..end]))
}

// Only request an alternative preprocessing branch for a simple feature switch
// enclosing the actual click. Never import project compiler flags or commands.
fn branch_flags(text: &str, offset: usize) -> Vec<CString> {
    let mut stack = Vec::new();
    for line in text[..offset].lines() {
        let Some(line) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let line = line.trim_start();
        let end = line.find(|c: char| !identifier(c)).unwrap_or(line.len());
        let (directive, condition) = line.split_at(end);
        let condition = condition.split("//").next().unwrap_or("").trim();
        match directive {
            "if" | "ifdef" | "ifndef" | "elif" => {
                if directive == "elif" {
                    stack.pop();
                }
                let (positive, name) = match condition.strip_prefix('!') {
                    Some(name) => (false, name.trim()),
                    None => (directive != "ifndef", condition),
                };
                let name = name
                    .strip_prefix("defined(")
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(name)
                    .trim();
                stack.push(
                    (!name.is_empty()
                        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && name.chars().all(identifier))
                    .then_some((name, positive)),
                );
            }
            "else" => {
                if let Some(Some((_, value))) = stack.last_mut() {
                    *value = !*value;
                }
            }
            "endif" => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack
        .into_iter()
        .flatten()
        .map(|(name, positive)| {
            CString::new(format!("{}{name}", if positive { "-D" } else { "-U" })).unwrap()
        })
        .collect()
}

pub(super) fn lookup(
    path: &Path,
    root: &Path,
    text: &str,
    offset: usize,
    declarations: bool,
    overlays: &[(PathBuf, String)],
) -> Option<Target> {
    let (clicked_range, clicked) = token(text, offset)?;
    let toolchain = toolchain()?;
    let old = set_library(Some(toolchain.library.clone()));
    let _restore = util::defer(|| {
        set_library(old);
    });
    let mut args = toolchain.arguments.clone();
    args.push(
        CString::new(
            if matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("h" | "mm")
            ) {
                "-xobjective-c++"
            } else {
                "-xc++"
            },
        )
        .unwrap(),
    );
    args.push(CString::new("-I").unwrap());
    args.push(CString::new(root.as_os_str().as_encoded_bytes()).ok()?);
    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let names = overlays
        .iter()
        .map(|(p, _)| CString::new(p.as_os_str().as_encoded_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let mut files = vec![CXUnsavedFile {
        Filename: path.as_ptr(),
        Contents: text.as_ptr().cast(),
        Length: text.len().try_into().ok()?,
    }];
    for ((_, contents), name) in overlays.iter().zip(&names) {
        files.push(CXUnsavedFile {
            Filename: name.as_ptr(),
            Contents: contents.as_ptr().cast(),
            Length: contents.len().try_into().ok()?,
        });
    }
    // All C strings and unsaved buffers outlive the translation units. Each
    // query owns its index; no Clang cursor or raw pointer leaves this scope.
    unsafe {
        let index = clang_createIndex(1, 0);
        if index.is_null() {
            return None;
        }
        let _drop = util::defer(|| clang_disposeIndex(index));
        let flags = branch_flags(text, offset);
        for alternative in [false, true] {
            if alternative {
                if flags.is_empty() {
                    break;
                }
                args.extend_from_slice(&flags);
            }
            let argv = args.iter().map(|arg| arg.as_ptr()).collect::<Vec<_>>();
            let mut tu = ptr::null_mut();
            if clang_parseTranslationUnit2(
                index,
                path.as_ptr(),
                argv.as_ptr(),
                argv.len().try_into().ok()?,
                files.as_mut_ptr(),
                files.len().try_into().ok()?,
                CXTranslationUnit_KeepGoing | CXTranslationUnit_RetainExcludedConditionalBlocks,
                &mut tu,
            ) != CXError_Success
                || tu.is_null()
            {
                continue;
            }
            let _dispose = util::defer(|| clang_disposeTranslationUnit(tu));
            let file = clang_getFile(tu, path.as_ptr());
            if file.is_null() {
                continue;
            }
            let location = clang_getLocationForOffset(tu, file, offset.try_into().ok()?);
            let cursor = clang_getCursor(tu, location);
            let referenced = clang_getCursorReferenced(cursor);
            if clang_Cursor_isNull(referenced) != 0 {
                continue;
            }
            let name = owned_string(clang_getCursorSpelling(referenced))?;
            let expected = match clicked {
                "(" => "operator()",
                "[" => "operator[]",
                word => word,
            };
            let kind = clang_getCursorKind(referenced);
            if name != expected
                || kind == CXCursor_MacroDefinition
                || kind == CXCursor_MacroExpansion
            {
                continue;
            }
            // A location inside an inactive/error region may resolve to an
            // enclosing declaration. Accept declarations only at their name.
            if clang_equalCursors(cursor, referenced) != 0
                && source_offset(clang_getCursorLocation(cursor)).1 as usize != clicked_range.start
            {
                continue;
            }
            // Clang can attach a recovery cursor even to an inaccessible or
            // invalid member. Diagnostics elsewhere in an incomplete project
            // do not invalidate a reference at the requested token.
            if (0..clang_getNumDiagnostics(tu)).any(|i| {
                let diagnostic = clang_getDiagnostic(tu, i);
                let _dispose = util::defer(|| clang_disposeDiagnostic(diagnostic));
                let (at_file, at) = source_offset(clang_getDiagnosticLocation(diagnostic));
                clang_getDiagnosticSeverity(diagnostic) >= CXDiagnostic_Error
                    && at_file == file
                    && clicked_range.contains(&(at as usize))
            }) {
                continue;
            }
            let mut target = referenced;
            if !declarations {
                let definition = clang_getCursorDefinition(referenced);
                if clang_Cursor_isNull(definition) == 0 {
                    target = definition;
                }
            }
            let (target_file, start) = source_offset(clang_getCursorLocation(target));
            if target_file.is_null()
                || (target_file == file && start as usize == clicked_range.start)
            {
                continue;
            }
            let path = PathBuf::from(owned_string(clang_getFileName(target_file))?)
                .canonicalize()
                .ok()?;
            let mut size = 0;
            let bytes = clang_getFileContents(tu, target_file, &mut size);
            if bytes.is_null() {
                continue;
            }
            let contents =
                std::str::from_utf8(std::slice::from_raw_parts(bytes.cast(), size)).ok()?;
            let start = start as usize;
            let tail = contents.get(start..)?;
            let width = if tail.starts_with(&name) {
                name.len()
            } else if name.starts_with("operator") && tail.starts_with("operator") {
                8
            } else {
                continue;
            };
            let normalized_start = start - contents[..start].matches("\r\n").count();
            return Some(Target {
                path,
                text: contents.replace("\r\n", "\n"),
                range: normalized_start..normalized_start + width,
            });
        }
    }
    None
}

unsafe fn owned_string(value: CXString) -> Option<String> {
    unsafe {
        let _dispose = util::defer(|| clang_disposeString(value));
        let ptr = clang_getCString(value);
        (!ptr.is_null())
            .then(|| CStr::from_ptr(ptr).to_str().ok().map(str::to_owned))
            .flatten()
    }
}

unsafe fn source_offset(location: CXSourceLocation) -> (CXFile, u32) {
    let mut file = ptr::null_mut();
    let mut offset = 0;
    unsafe {
        clang_getSpellingLocation(
            location,
            &mut file,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut offset,
        );
    }
    (file, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_follow_the_clicked_branch() {
        let text = "#if OTHER\n#endif\n#ifdef OUTER\n#if INNER\n#else\nvalue\n#endif\n#endif";
        let flags = branch_flags(text, text.find("value").unwrap());
        assert_eq!(
            flags,
            [
                CString::new("-DOUTER").unwrap(),
                CString::new("-UINNER").unwrap()
            ]
        );
    }

    #[test]
    #[ignore = "requires a system C++ toolchain and libclang"]
    fn unsaved_header_determines_overload_and_target_range() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("main.cpp");
        let header = root.join("widget.h");
        let disk = "struct Widget {\r\n  void pick(int);\r\n};\r\n";
        let edited = "struct Widget {\n  void pick(float);\n  void pick(int);\n};\n";
        let code = "#include \"widget.h\"\nvoid run(Widget w) { w.pick(1); }";
        std::fs::write(&header, disk).unwrap();
        std::fs::write(&source, "").unwrap();
        for (overlays, expected) in [
            (Vec::new(), disk.replace("\r\n", "\n")),
            (vec![(header.clone(), edited.to_owned())], edited.to_owned()),
        ] {
            let hit = lookup(
                &source,
                &root,
                code,
                code.find("pick").unwrap(),
                true,
                &overlays,
            )
            .unwrap();
            assert_eq!(hit.path, header);
            assert_eq!(hit.text, expected);
            assert_eq!(hit.range.start, expected.find("pick(int)").unwrap());
        }
        let private = "class Hidden { void pick(); }; void run(Hidden h) { h.pick(); }";
        assert!(
            lookup(
                &source,
                &root,
                private,
                private.rfind("pick").unwrap(),
                false,
                &[]
            )
            .is_none()
        );
    }
}
