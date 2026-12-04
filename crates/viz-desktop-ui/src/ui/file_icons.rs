//! Full-color filetype SVG icons vendored from
//! `material-extensions/vscode-material-icon-theme` (MIT, see
//! `crates/viz-desktop/icons/files/LICENSE`).
//!
//! Each icon is a static [`rune::Icon::svg`] that Rune rasterizes in full color
//! via `resvg` and caches in its bounded icon image cache.

use rune::Icon;

macro_rules! mat_icon {
    ($ident:ident, $name:literal) => {
        const $ident: Icon = Icon::svg(
            concat!("mat:", $name),
            include_str!(concat!("../../icons/files/", $name, ".svg")),
        );
    };
}

mat_icon!(ASTRO, "astro");
mat_icon!(AUDIO, "audio");
mat_icon!(BUN, "bun");
mat_icon!(C, "c");
mat_icon!(CERTIFICATE, "certificate");
mat_icon!(CLOJURE, "clojure");
mat_icon!(CMAKE, "cmake");
mat_icon!(CONSOLE, "console");
mat_icon!(CPP, "cpp");
mat_icon!(CSHARP, "csharp");
mat_icon!(CSS, "css");
mat_icon!(DART, "dart");
mat_icon!(DATABASE, "database");
mat_icon!(DENO, "deno");
mat_icon!(DIFF, "diff");
mat_icon!(DOCKER, "docker");
mat_icon!(DOCUMENT, "document");
mat_icon!(ELIXIR, "elixir");
mat_icon!(ESLINT, "eslint");
mat_icon!(FONT, "font");
mat_icon!(GIT, "git");
mat_icon!(GO, "go");
mat_icon!(GRAPHQL, "graphql");
mat_icon!(HASKELL, "haskell");
mat_icon!(HTML, "html");
mat_icon!(IMAGE, "image");
mat_icon!(JAVA, "java");
mat_icon!(JAVASCRIPT, "javascript");
mat_icon!(JSON, "json");
mat_icon!(KOTLIN, "kotlin");
mat_icon!(LOCK, "lock");
mat_icon!(LOG, "log");
mat_icon!(LUA, "lua");
mat_icon!(MAKEFILE, "makefile");
mat_icon!(MARKDOWN, "markdown");
mat_icon!(NEXT, "next");
mat_icon!(NIX, "nix");
mat_icon!(NODEJS, "nodejs");
mat_icon!(NPM, "npm");
mat_icon!(OCAML, "ocaml");
mat_icon!(PDF, "pdf");
mat_icon!(PHP, "php");
mat_icon!(PNPM, "pnpm");
mat_icon!(PRETTIER, "prettier");
mat_icon!(PRISMA, "prisma");
mat_icon!(PROTO, "proto");
mat_icon!(PYTHON, "python");
mat_icon!(R, "r");
mat_icon!(REACT, "react");
mat_icon!(REACT_TS, "react_ts");
mat_icon!(README, "readme");
mat_icon!(RUBY, "ruby");
mat_icon!(RUST, "rust");
mat_icon!(SASS, "sass");
mat_icon!(SCALA, "scala");
mat_icon!(SETTINGS, "settings");
mat_icon!(SVELTE, "svelte");
mat_icon!(SVG, "svg");
mat_icon!(SWIFT, "swift");
mat_icon!(TABLE, "table");
mat_icon!(TAILWINDCSS, "tailwindcss");
mat_icon!(TERRAFORM, "terraform");
mat_icon!(TEX, "tex");
mat_icon!(TOML, "toml");
mat_icon!(TSCONFIG, "tsconfig");
mat_icon!(TUNE, "tune");
mat_icon!(TYPESCRIPT, "typescript");
mat_icon!(TYPESCRIPT_DEF, "typescript-def");
mat_icon!(VIDEO, "video");
mat_icon!(VIM, "vim");
mat_icon!(VITE, "vite");
mat_icon!(VUE, "vue");
mat_icon!(WEBASSEMBLY, "webassembly");
mat_icon!(XML, "xml");
mat_icon!(YAML, "yaml");
mat_icon!(YARN, "yarn");
mat_icon!(ZIG, "zig");
mat_icon!(ZIP, "zip");

/// Returns the full-color Material filetype icon for `path` (or filename).
///
/// Matches exact filenames first (case-insensitive), then compound extensions
/// such as `.d.ts`, then single file extensions, falling back to [`DOCUMENT`].
#[must_use]
pub fn file_icon(path: &str) -> &'static Icon {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();

    if let Some(icon) = exact_filename_icon(&name) {
        return icon;
    }
    if name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts") {
        return &TYPESCRIPT_DEF;
    }
    if name.starts_with("dockerfile") {
        return &DOCKER;
    }
    if name.starts_with(".env") {
        return &TUNE;
    }
    if name.starts_with("eslint") || name.starts_with(".eslint") {
        return &ESLINT;
    }
    if name.starts_with("prettier") || name.starts_with(".prettier") {
        return &PRETTIER;
    }
    if name.starts_with("tailwind.config") {
        return &TAILWINDCSS;
    }
    if name.starts_with("vite.config") {
        return &VITE;
    }
    if name.starts_with("next.config") {
        return &NEXT;
    }
    if name.starts_with("tsconfig") || name.starts_with("jsconfig") {
        return &TSCONFIG;
    }

    let Some((_, ext)) = name.rsplit_once('.') else {
        return &DOCUMENT;
    };
    extension_icon(ext).unwrap_or(&DOCUMENT)
}

/// Returns the full-color Material filetype icon for a Markdown code-fence
/// language tag (e.g. `"rs"`, `"rust"`, `"bash"`, `"tsx"`).
#[must_use]
pub fn language_icon(lang: Option<&str>) -> &'static Icon {
    let Some(raw) = lang.map(str::trim).filter(|s| !s.is_empty()) else {
        return &DOCUMENT;
    };
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "rust" | "rs" => &RUST,
        "python" | "py" | "py3" => &PYTHON,
        "typescript" | "ts" => &TYPESCRIPT,
        "tsx" => &REACT_TS,
        "javascript" | "js" => &JAVASCRIPT,
        "jsx" => &REACT,
        "bash" | "sh" | "zsh" | "fish" | "shell" | "console" | "powershell" | "ps1" => &CONSOLE,
        "markdown" | "md" => &MARKDOWN,
        "dockerfile" | "docker" => &DOCKER,
        "makefile" | "make" => &MAKEFILE,
        "cmake" => &CMAKE,
        "diff" | "patch" => &DIFF,
        "csharp" | "cs" | "c#" => &CSHARP,
        "cpp" | "c++" | "cxx" => &CPP,
        "golang" | "go" => &GO,
        "haskell" | "hs" => &HASKELL,
        "elixir" | "ex" | "exs" => &ELIXIR,
        "ocaml" | "ml" | "mli" => &OCAML,
        "clojure" | "clj" => &CLOJURE,
        "kotlin" | "kt" => &KOTLIN,
        "ruby" | "rb" => &RUBY,
        "latex" | "tex" => &TEX,
        "protobuf" | "proto" => &PROTO,
        "graphql" | "gql" => &GRAPHQL,
        "terraform" | "tf" | "hcl" => &TERRAFORM,
        "sql" | "sqlite" | "postgres" | "postgresql" | "mysql" => &DATABASE,
        "wasm" | "wat" | "webassembly" => &WEBASSEMBLY,
        other => extension_icon(other).unwrap_or(&DOCUMENT),
    }
}

fn exact_filename_icon(name: &str) -> Option<&'static Icon> {
    Some(match name {
        "cargo.toml" => &RUST,
        "cargo.lock" | "flake.lock" | "package-lock.json" | "poetry.lock" | "uv.lock"
        | "gemfile.lock" | "composer.lock" | "go.sum" => &LOCK,
        "package.json" | ".nvmrc" | ".node-version" => &NODEJS,
        ".npmrc" | ".npmignore" => &NPM,
        "pnpm-lock.yaml" | "pnpm-workspace.yaml" => &PNPM,
        "yarn.lock" | ".yarnrc" | ".yarnrc.yml" => &YARN,
        "bun.lock" | "bun.lockb" | "bunfig.toml" => &BUN,
        "deno.json" | "deno.jsonc" | "deno.lock" => &DENO,
        "readme" | "readme.md" | "readme.txt" | "readme.rst" => &README,
        "license" | "license.md" | "license.txt" | "copying" | "notice" => &CERTIFICATE,
        "makefile" | "gnumakefile" | "justfile" => &MAKEFILE,
        "cmakelists.txt" => &CMAKE,
        "dockerfile"
        | "docker-compose.yml"
        | "docker-compose.yaml"
        | "compose.yml"
        | "compose.yaml"
        | ".dockerignore" => &DOCKER,
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitkeep" => &GIT,
        ".editorconfig"
        | ".tool-versions"
        | "rust-toolchain"
        | "rust-toolchain.toml"
        | "rustfmt.toml"
        | "clippy.toml"
        | "treefmt.toml" => &SETTINGS,
        "gemfile" | "rakefile" => &RUBY,
        "vimrc" | ".vimrc" | "init.vim" => &VIM,
        _ => return None,
    })
}

fn extension_icon(ext: &str) -> Option<&'static Icon> {
    Some(match ext {
        "rs" => &RUST,
        "py" | "pyi" | "pyw" | "ipynb" => &PYTHON,
        "ts" | "mts" | "cts" => &TYPESCRIPT,
        "tsx" => &REACT_TS,
        "js" | "mjs" | "cjs" => &JAVASCRIPT,
        "jsx" => &REACT,
        "md" | "mdx" | "markdown" => &MARKDOWN,
        "json" | "jsonc" | "json5" | "jsonl" => &JSON,
        "toml" => &TOML,
        "yaml" | "yml" => &YAML,
        "nix" => &NIX,
        "html" | "htm" | "xhtml" => &HTML,
        "css" => &CSS,
        "scss" | "sass" | "less" => &SASS,
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "ps1" | "bat" | "cmd" => &CONSOLE,
        "sql" | "sqlite" | "sqlite3" | "db" | "ddb" => &DATABASE,
        "lock" => &LOCK,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "avif" | "tiff" | "heic" => {
            &IMAGE
        }
        "svg" => &SVG,
        "pdf" => &PDF,
        "go" => &GO,
        "c" | "h" => &C,
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => &CPP,
        "java" | "jar" => &JAVA,
        "kt" | "kts" => &KOTLIN,
        "swift" => &SWIFT,
        "rb" | "erb" | "gemspec" => &RUBY,
        "php" => &PHP,
        "zig" | "zon" => &ZIG,
        "lua" => &LUA,
        "mk" | "mak" => &MAKEFILE,
        "cmake" => &CMAKE,
        "env" | "ini" | "cfg" | "conf" | "properties" => &TUNE,
        "diff" | "patch" => &DIFF,
        "log" => &LOG,
        "xml" | "plist" | "xsd" | "xsl" => &XML,
        "csv" | "tsv" | "xls" | "xlsx" | "parquet" => &TABLE,
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" => &ZIP,
        "vim" => &VIM,
        "proto" => &PROTO,
        "graphql" | "gql" => &GRAPHQL,
        "svelte" => &SVELTE,
        "vue" => &VUE,
        "astro" => &ASTRO,
        "ex" | "exs" | "eex" | "heex" => &ELIXIR,
        "hs" | "lhs" | "cabal" => &HASKELL,
        "ml" | "mli" | "mll" | "mly" => &OCAML,
        "dart" => &DART,
        "cs" | "csx" => &CSHARP,
        "clj" | "cljs" | "cljc" | "edn" => &CLOJURE,
        "scala" | "sc" | "sbt" => &SCALA,
        "r" | "rmd" => &R,
        "tex" | "sty" | "bib" => &TEX,
        "wasm" | "wat" => &WEBASSEMBLY,
        "prisma" => &PRISMA,
        "tf" | "tfvars" | "hcl" => &TERRAFORM,
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" => &AUDIO,
        "mp4" | "mov" | "mkv" | "webm" | "avi" => &VIDEO,
        "ttf" | "otf" | "woff" | "woff2" => &FONT,
        "pem" | "crt" | "cer" | "key" => &CERTIFICATE,
        "txt" | "rst" | "org" | "adoc" => &DOCUMENT,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_filenames_extensions_and_languages() {
        assert_eq!(file_icon("crates/viz/src/main.rs").name, "mat:rust");
        assert_eq!(file_icon("ASTRA_HANDOFF.md").name, "mat:markdown");
        assert_eq!(file_icon("README.md").name, "mat:readme");
        assert_eq!(file_icon("atelier_share.py").name, "mat:python");
        assert_eq!(file_icon("types.d.ts").name, "mat:typescript-def");
        assert_eq!(file_icon("Cargo.lock").name, "mat:lock");
        assert_eq!(file_icon("flake.nix").name, "mat:nix");
        assert_eq!(file_icon("Dockerfile.prod").name, "mat:docker");
        assert_eq!(file_icon("unknown.xyz").name, "mat:document");

        assert_eq!(language_icon(Some("rs")).name, "mat:rust");
        assert_eq!(language_icon(Some("bash")).name, "mat:console");
        assert_eq!(language_icon(Some("tsx")).name, "mat:react_ts");
        assert_eq!(language_icon(None).name, "mat:document");
    }

    #[test]
    fn all_vendored_icons_have_valid_view_boxes() {
        let all = [
            &ASTRO,
            &AUDIO,
            &BUN,
            &C,
            &CERTIFICATE,
            &CLOJURE,
            &CMAKE,
            &CONSOLE,
            &CPP,
            &CSHARP,
            &CSS,
            &DART,
            &DATABASE,
            &DENO,
            &DIFF,
            &DOCKER,
            &DOCUMENT,
            &ELIXIR,
            &ESLINT,
            &FONT,
            &GIT,
            &GO,
            &GRAPHQL,
            &HASKELL,
            &HTML,
            &IMAGE,
            &JAVA,
            &JAVASCRIPT,
            &JSON,
            &KOTLIN,
            &LOCK,
            &LOG,
            &LUA,
            &MAKEFILE,
            &MARKDOWN,
            &NEXT,
            &NIX,
            &NODEJS,
            &NPM,
            &OCAML,
            &PDF,
            &PHP,
            &PNPM,
            &PRETTIER,
            &PRISMA,
            &PROTO,
            &PYTHON,
            &R,
            &REACT,
            &REACT_TS,
            &README,
            &RUBY,
            &RUST,
            &SASS,
            &SCALA,
            &SETTINGS,
            &SVELTE,
            &SVG,
            &SWIFT,
            &TABLE,
            &TAILWINDCSS,
            &TERRAFORM,
            &TEX,
            &TOML,
            &TSCONFIG,
            &TUNE,
            &TYPESCRIPT,
            &TYPESCRIPT_DEF,
            &VIDEO,
            &VIM,
            &VITE,
            &VUE,
            &WEBASSEMBLY,
            &XML,
            &YAML,
            &YARN,
            &ZIG,
            &ZIP,
        ];
        for icon in all {
            assert!(
                icon.view_box().is_some(),
                "missing or invalid viewBox for {}",
                icon.name
            );
        }
    }
}
