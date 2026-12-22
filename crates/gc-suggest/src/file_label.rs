//! Short descriptions for file rows: what a file is, by extension, where a
//! symlink points, and whether a file without a known extension can be run.

use std::path::Path;

use crate::types::{Suggestion, SuggestionSource};

/// Describe the file rows of an already ranked list. Runs after ranking so
/// that it costs one `lstat` per row that can be shown, not one per
/// directory entry.
pub(crate) fn describe_files(suggestions: &mut [Suggestion], cwd: &Path) {
    for s in suggestions {
        if s.source != SuggestionSource::Filesystem || s.description.is_some() {
            continue;
        }
        // `link/` would resolve the link instead of describing it.
        let path = crate::filesystem::absolute(s.text.trim_end_matches('/'), cwd);
        s.description = describe(&path);
    }
}

fn describe(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        return Some(format!("→ {}", target.display()));
    }
    if !meta.is_file() {
        return None;
    }
    if let Some(label) = path
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(extension_label)
    {
        return Some(label.to_string());
    }
    is_executable(&meta).then(|| "executable".to_string())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

fn extension_label(ext: &str) -> Option<&'static str> {
    Some(match ext.to_ascii_lowercase().as_str() {
        "rs" => "Rust",
        "py" | "pyi" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "mts" | "cts" => "TypeScript",
        "jsx" | "tsx" => "React",
        "go" => "Go",
        "c" => "C",
        "cc" | "cpp" | "cxx" => "C++",
        "h" | "hh" | "hpp" => "C/C++ header",
        "cs" => "C#",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "swift" => "Swift",
        "rb" => "Ruby",
        "php" => "PHP",
        "lua" => "Lua",
        "zig" => "Zig",
        "ex" | "exs" => "Elixir",
        "hs" => "Haskell",
        "scala" => "Scala",
        "sql" => "SQL",
        "sh" | "bash" | "zsh" | "fish" => "shell script",
        "html" | "htm" => "HTML",
        "css" | "scss" | "sass" | "less" => "stylesheet",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "json" | "jsonc" | "jsonl" => "JSON",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "xml" | "plist" => "XML",
        "csv" | "tsv" => "table",
        "ini" | "cfg" | "conf" | "env" => "config",
        "lock" => "lockfile",
        "nix" => "Nix",
        "tf" | "tfvars" => "Terraform",
        "proto" => "Protocol Buffers",
        "graphql" | "gql" => "GraphQL",
        "md" | "markdown" | "mdx" => "Markdown",
        "txt" | "rst" | "adoc" => "text",
        "log" => "log",
        "diff" | "patch" => "patch",
        "ipynb" => "notebook",
        "pdf" => "PDF",
        "doc" | "docx" | "odt" | "rtf" | "pages" => "document",
        "xls" | "xlsx" | "ods" | "numbers" => "spreadsheet",
        "ppt" | "pptx" | "odp" | "key" => "presentation",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "heic" | "bmp" | "tiff" | "ico"
        | "svg" => "image",
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => "video",
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "opus" => "audio",
        "ttf" | "otf" | "woff" | "woff2" => "font",
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" => "archive",
        "dmg" | "iso" => "disk image",
        "pkg" | "deb" | "rpm" | "apk" => "package",
        "db" | "sqlite" | "sqlite3" => "database",
        "wasm" => "WebAssembly",
        "pem" | "crt" | "cer" => "certificate",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SuggestionKind;

    fn row(text: &str) -> Suggestion {
        Suggestion {
            text: text.into(),
            kind: SuggestionKind::FilePath,
            source: SuggestionSource::Filesystem,
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn rows_say_what_the_file_is() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        for name in ["clip.MP4", "main.rs", "plain", "run"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        std::fs::set_permissions(dir.join("run"), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::create_dir(dir.join("sub.zip")).unwrap();
        symlink("sub.zip", dir.join("link")).unwrap();
        symlink("../gone", dir.join("dangling.rs")).unwrap();

        let mut rows: Vec<_> = [
            "clip.MP4",
            "./main.rs",
            "plain",
            "run",
            "sub.zip/",
            "link/",
            "dangling.rs",
            "missing.rs",
        ]
        .map(row)
        .into();
        rows.push(Suggestion {
            description: Some("kept".into()),
            ..row("main.rs")
        });
        rows.push(Suggestion {
            source: SuggestionSource::History,
            ..row("main.rs")
        });
        describe_files(&mut rows, dir);
        let got: Vec<_> = rows.iter().map(|s| s.description.as_deref()).collect();
        assert_eq!(
            got,
            [
                Some("video"),
                Some("Rust"),
                None,
                Some("executable"),
                None,
                Some("→ sub.zip"),
                Some("→ ../gone"),
                None,
                Some("kept"),
                None,
            ]
        );
    }
}
