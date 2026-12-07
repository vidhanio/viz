//! Parsing and formatting for `file://` links, local file URIs, and line-range
//! locations shared across viz clients.

use std::path::PathBuf;

use viz_protocol::Location;

/// A one-based, inclusive line range `(start, end)`.
pub type LineRange = (usize, usize);

/// A parsed file link: its path and optional line range.
pub type FileLink = (String, Option<LineRange>);

/// Parses a `file://` URL into a [`FileLink`], decoding `#L10` / `#L10-L25` /
/// `:10` / `:10-25` line fragments.
#[must_use]
pub fn parse_file_link(raw: &str) -> Option<FileLink> {
    if !raw.starts_with("file://") {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    let mut lines = parsed.fragment().and_then(parse_line_fragment);
    let mut path = parsed.to_file_path().ok().map_or_else(
        || parsed.path().to_owned(),
        |path| path.display().to_string(),
    );
    if lines.is_none()
        && let Some((stripped, suffix_lines)) = split_colon_lines(&path)
    {
        let len = stripped.len();
        path.truncate(len);
        lines = Some(suffix_lines);
    }
    (!path.is_empty()).then_some((path, lines))
}

/// Parses a local `file://` URI (empty host or `localhost`) into a [`PathBuf`],
/// rejecting non-local hostnames and non-`file` schemes.
#[must_use]
pub fn parse_file_uri(raw: &str) -> Option<PathBuf> {
    if !raw.starts_with("file://") {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    match parsed.host_str() {
        None | Some("" | "localhost") => parsed.to_file_path().ok(),
        Some(_) => None,
    }
}

/// Formats an absolute local file path as a `file://` URI.
#[must_use]
pub fn path_to_file_url(path: &str) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

/// Converts a normalized protocol [`Location`] to a 1-based [`LineRange`],
/// preserving single-line jumps when `end_line` is absent.
#[must_use]
pub fn line_range(location: Location) -> Option<LineRange> {
    let start = usize::try_from(location.line?).ok().filter(|&n| n > 0)?;
    let end = location
        .end_line
        .and_then(|end| usize::try_from(end).ok())
        .map_or(start, |end| end.max(start));
    Some((start, end))
}

fn parse_line_fragment(fragment: &str) -> Option<LineRange> {
    let trimmed = fragment.trim().trim_start_matches(['L', 'l']);
    if let Some((start_text, end_text)) = trimmed.split_once('-') {
        let start = start_text
            .trim_start_matches(['L', 'l'])
            .parse::<usize>()
            .ok()?;
        let end = end_text
            .trim_start_matches(['L', 'l'])
            .parse::<usize>()
            .ok()?;
        return (start > 0).then_some((start, end.max(start)));
    }
    let start = trimmed.split(':').next()?.parse::<usize>().ok()?;
    (start > 0).then_some((start, start))
}

fn split_colon_lines(path: &str) -> Option<(&str, LineRange)> {
    let (prefix, tail) = path.rsplit_once(':')?;
    if prefix.is_empty() || tail.is_empty() {
        return None;
    }
    if let Some((start_text, end_text)) = tail.split_once('-')
        && let (Ok(start), Ok(end)) = (start_text.parse::<usize>(), end_text.parse::<usize>())
        && start > 0
    {
        return Some((prefix, (start, end.max(start))));
    }
    if let Ok(line) = tail.parse::<usize>()
        && line > 0
    {
        if let Some((outer_prefix, prev_tail)) = prefix.rsplit_once(':')
            && let Ok(outer_line) = prev_tail.parse::<usize>()
            && outer_line > 0
        {
            return Some((outer_prefix, (outer_line, outer_line)));
        }
        return Some((prefix, (line, line)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_links_with_fragments_and_colon_lines() {
        assert_eq!(
            parse_file_link("file:///home/me/Cargo.toml#L100"),
            Some(("/home/me/Cargo.toml".into(), Some((100, 100))))
        );
        assert_eq!(
            parse_file_link("file:///home/me/a%20b.rs#L10-L25"),
            Some(("/home/me/a b.rs".into(), Some((10, 25))))
        );
        assert_eq!(
            parse_file_link("file:///home/me/lib.rs:42:7"),
            Some(("/home/me/lib.rs".into(), Some((42, 42))))
        );
        assert_eq!(
            parse_file_link("file:///home/me/lib.rs:12-20"),
            Some(("/home/me/lib.rs".into(), Some((12, 20))))
        );
        assert_eq!(parse_file_link("https://example.com"), None);
    }

    #[test]
    fn parses_local_file_uris_only() {
        assert_eq!(
            parse_file_uri("file:///tmp/my%20file.png"),
            Some(PathBuf::from("/tmp/my file.png"))
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp/test.txt"),
            Some(PathBuf::from("/tmp/test.txt"))
        );
        assert_eq!(parse_file_uri("file://remote-host/tmp/test.txt"), None);
        assert_eq!(parse_file_uri("/tmp/test.txt"), None);
    }
}
