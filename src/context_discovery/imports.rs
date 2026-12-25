//! Restricted-path-aware confined `@import` expansion for workspace context files (`R13`, `CS-37`).
//!
//! Expands recursive `@path/to/file` references in discovered `AGENTS.md` / `CLAUDE.md` context
//! files strictly within `workspace_root` via [`SafeDir`], while refusing to open or include any
//! direct or transitive import matching user-configured `restricted_paths` (emitting a warning for
//! every skipped path).

#![forbid(unsafe_code)]

use std::path::{Component, Path, PathBuf, is_separator};

use oms_context_discovery::{
    AtImportConfig, ContextFile, DEFAULT_MAX_AT_IMPORT_DEPTH, DEFAULT_MAX_AT_IMPORT_EXPANSIONS,
    DEFAULT_MAX_AT_IMPORT_TOTAL_BYTES,
};
use oms_contracts::ContentDigest;
use oms_platform_fs_safe::{FsSafeError, SafeDir, WorkspaceBoundary, validate_relative_path};
use oms_platform_user::{canonicalize, home_dir};

use crate::config::OmsResult;

/// Result of filtering context files and expanding permitted `@import` directives.
pub(super) struct RestrictedContextExpansion {
    pub(super) files: Vec<ContextFile>,
    pub(super) warnings: Vec<String>,
}

/// Filter `files` and expand `@import` directives while omitting any context file or direct/nested
/// `@import` target covered by `restricted_paths`, emitting a warning for each skipped path.
pub(super) fn expand_context_files_with_restricted_paths(
    files: Vec<ContextFile>,
    workspace_root: &Path,
    restricted_paths: &[String],
) -> OmsResult<RestrictedContextExpansion> {
    let canonical_root = canonicalize(workspace_root).map_err(|error| {
        format!(
            "failed canonicalizing workspace root `{}` for context discovery: {error}",
            workspace_root.display()
        )
    })?;
    let safe_root = SafeDir::open(&canonical_root).map_err(|error| {
        format!(
            "failed opening confined workspace root `{}`: {error}",
            canonical_root.display()
        )
    })?;
    let boundary = WorkspaceBoundary::new(&canonical_root).map_err(|error| {
        format!(
            "failed initializing workspace boundary `{}`: {error}",
            canonical_root.display()
        )
    })?;
    let matcher = RestrictedPathMatcher::new(workspace_root, &canonical_root, restricted_paths);
    let config = AtImportConfig {
        max_depth: DEFAULT_MAX_AT_IMPORT_DEPTH,
        max_expansions: DEFAULT_MAX_AT_IMPORT_EXPANSIONS,
        max_total_bytes: DEFAULT_MAX_AT_IMPORT_TOTAL_BYTES,
    };

    let mut expanded_files = Vec::with_capacity(files.len());
    let mut warnings = Vec::new();

    for mut file in files {
        let source_rel = resolve_initial_rel_path(&file.path, &canonical_root, &boundary);
        if !source_rel.is_empty() && matcher.is_restricted(&source_rel) {
            warnings.push(format!(
                "Skipped workspace context file `{}` because it matches `restricted_paths`.",
                file.display_path
            ));
            continue;
        }

        let mut state = ExpansionState {
            safe_root: &safe_root,
            boundary: &boundary,
            matcher: &matcher,
            config,
            expansions: 0,
            used_bytes: file.content.len(),
            warnings: &mut warnings,
        };
        let mut active_chain = vec![source_rel.clone()];
        let base_dir_components = parent_components(&source_rel);
        let expanded = expand_document(
            &file.content,
            &base_dir_components,
            &mut active_chain,
            &mut state,
        );
        file.content_digest = ContentDigest::sha256_of(expanded.as_bytes());
        file.content = expanded;
        expanded_files.push(file);
    }

    Ok(RestrictedContextExpansion {
        files: expanded_files,
        warnings,
    })
}

/// Matches workspace-relative paths against user-configured `restricted_paths` entries using the
/// same component-prefix and fail-closed semantics as `ApprovalPolicyConfig`.
struct RestrictedPathMatcher {
    restrict_all: bool,
    relative_prefixes: Vec<PathBuf>,
    absolute_prefixes: Vec<PathBuf>,
    workspace_root: PathBuf,
    canonical_root: PathBuf,
}

impl RestrictedPathMatcher {
    fn new(workspace_root: &Path, canonical_root: &Path, entries: &[String]) -> Self {
        let home = home_dir();
        let mut restrict_all = false;
        let mut relative_prefixes = Vec::new();
        let mut absolute_prefixes = Vec::new();

        for raw in entries {
            let entry = raw.trim();
            if entry.is_empty() {
                continue;
            }
            let path = match (entry.strip_prefix('~'), home.as_deref()) {
                (Some(""), Some(home_path)) => home_path.to_path_buf(),
                (Some(rest), Some(home_path)) if rest.starts_with(is_separator) => {
                    home_path.join(rest.trim_start_matches(is_separator))
                }
                _ => PathBuf::from(entry),
            };
            // Any entry containing `..` fails closed by restricting every path (matching runtime).
            if path.components().any(|part| part == Component::ParentDir) {
                restrict_all = true;
                continue;
            }
            if path.is_absolute() {
                let real_entry = canonicalize(&path).unwrap_or_else(|_| path.clone());
                for candidate in [&path, &real_entry] {
                    let clean: PathBuf = candidate.components().collect();
                    absolute_prefixes.push(clean.clone());
                    for root in [workspace_root, canonical_root] {
                        if let Ok(inside) = clean.strip_prefix(root) {
                            if inside.as_os_str().is_empty() {
                                restrict_all = true;
                            } else {
                                relative_prefixes.push(inside.components().collect());
                            }
                        }
                    }
                }
            } else {
                let clean: PathBuf = path
                    .components()
                    .filter(|part| *part != Component::CurDir)
                    .collect();
                if clean.as_os_str().is_empty() {
                    restrict_all = true;
                } else {
                    relative_prefixes.push(clean);
                }
            }
        }

        Self {
            restrict_all,
            relative_prefixes,
            absolute_prefixes,
            workspace_root: workspace_root.to_path_buf(),
            canonical_root: canonical_root.to_path_buf(),
        }
    }

    fn is_restricted(&self, rel_slash_path: &str) -> bool {
        if self.restrict_all {
            return true;
        }
        let rel = Path::new(rel_slash_path);
        if self
            .relative_prefixes
            .iter()
            .any(|prefix| rel.starts_with(prefix))
        {
            return true;
        }
        if !self.absolute_prefixes.is_empty() {
            let abs_canonical = self.canonical_root.join(rel);
            let abs_raw = self.workspace_root.join(rel);
            if self
                .absolute_prefixes
                .iter()
                .any(|prefix| abs_canonical.starts_with(prefix) || abs_raw.starts_with(prefix))
            {
                return true;
            }
        }
        false
    }
}

struct ExpansionState<'scope> {
    safe_root: &'scope SafeDir,
    boundary: &'scope WorkspaceBoundary,
    matcher: &'scope RestrictedPathMatcher,
    config: AtImportConfig,
    expansions: usize,
    used_bytes: usize,
    warnings: &'scope mut Vec<String>,
}

fn forward_slash_display(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        if let Component::Normal(segment) = component {
            parts.push(segment.to_string_lossy().into_owned());
        }
    }
    parts.join("/")
}

fn resolve_initial_rel_path(
    source_file: &Path,
    canonical_root: &Path,
    boundary: &WorkspaceBoundary,
) -> String {
    let candidate = canonicalize(source_file).unwrap_or_else(|_| source_file.to_path_buf());
    if let Ok(rel) = candidate.strip_prefix(canonical_root) {
        return forward_slash_display(rel);
    }
    if let Ok(rel) = boundary.relative_without_io(&candidate) {
        return forward_slash_display(&rel);
    }
    source_file
        .file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned())
}

fn parent_components(rel_file: &str) -> Vec<String> {
    let mut parts: Vec<String> = rel_file
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    parts.pop();
    parts
}

fn expand_document(
    content: &str,
    base_dir_components: &[String],
    active_chain: &mut Vec<String>,
    state: &mut ExpansionState<'_>,
) -> String {
    let segments = split_markdown_segments(content);
    let mut output = String::with_capacity(content.len());
    for segment in segments {
        match segment {
            MarkdownSegment::Code(raw) => output.push_str(raw),
            MarkdownSegment::Text(raw) => {
                let expanded_segment =
                    expand_text_segment(raw, base_dir_components, active_chain, state);
                output.push_str(&expanded_segment);
            }
        }
    }
    output
}

fn expand_text_segment(
    text: &str,
    base_dir_components: &[String],
    active_chain: &mut Vec<String>,
    state: &mut ExpansionState<'_>,
) -> String {
    if !text.contains('@') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for line_with_ending in text.split_inclusive('\n') {
        let (line, ending) = match line_with_ending.strip_suffix('\n') {
            Some(stripped) => (stripped, "\n"),
            None => (line_with_ending, ""),
        };
        if line.contains('@') {
            let expanded_line = expand_line(line, base_dir_components, active_chain, state);
            out.push_str(&expanded_line);
        } else {
            out.push_str(line);
        }
        out.push_str(ending);
    }
    out
}

struct ImportMatch {
    at_byte: usize,
    end_byte: usize,
    raw_token: String,
    unescaped_path: String,
}

fn expand_line(
    line: &str,
    base_dir_components: &[String],
    active_chain: &mut Vec<String>,
    state: &mut ExpansionState<'_>,
) -> String {
    let code_spans = find_inline_code_spans(line);
    let matches = find_line_imports(line, &code_spans);
    if matches.is_empty() {
        return line.to_owned();
    }

    let mut out = String::with_capacity(line.len());
    let mut cursor: usize = 0;
    for found in matches {
        if let Some(prefix) = line.get(cursor..found.at_byte) {
            out.push_str(prefix);
        }
        let replacement = resolve_and_expand(&found, base_dir_components, active_chain, state);
        match replacement {
            Some(expanded_body) => out.push_str(&expanded_body),
            None => {
                if let Some(original) = line.get(found.at_byte..found.end_byte) {
                    out.push_str(original);
                }
            }
        }
        cursor = found.end_byte;
    }
    if let Some(suffix) = line.get(cursor..) {
        out.push_str(suffix);
    }
    out
}

fn resolve_and_expand(
    found: &ImportMatch,
    base_dir_components: &[String],
    active_chain: &mut Vec<String>,
    state: &mut ExpansionState<'_>,
) -> Option<String> {
    let current_depth = active_chain.len().saturating_sub(1);
    if current_depth >= state.config.max_depth {
        state.warnings.push(format!(
            "Skipped @import `{}`: maximum import depth ({}) reached.",
            found.raw_token, state.config.max_depth
        ));
        return None;
    }

    if state.expansions >= state.config.max_expansions {
        state.warnings.push(format!(
            "Skipped @import `{}`: maximum expansion count ({}) exceeded.",
            found.raw_token, state.config.max_expansions
        ));
        return None;
    }

    let rel_path = match resolve_confined_import_rel(
        &found.unescaped_path,
        base_dir_components,
        state.boundary,
    ) {
        Ok(rel) => rel,
        Err(reason) => {
            state
                .warnings
                .push(format!("Skipped @import `{}`: {reason}.", found.raw_token));
            return None;
        }
    };

    if state.matcher.is_restricted(&rel_path) {
        state.warnings.push(format!(
            "Skipped @import `{}` (`{rel_path}`): path matches `restricted_paths`.",
            found.raw_token
        ));
        return None;
    }

    if active_chain.iter().any(|existing| existing == &rel_path) {
        state.warnings.push(format!(
            "Skipped @import `{}`: cycle detected on `{rel_path}`.",
            found.raw_token
        ));
        return None;
    }

    let token_bytes = found.end_byte.saturating_sub(found.at_byte);
    let base_without_token = state.used_bytes.saturating_sub(token_bytes);
    let Some(remaining_budget) = state.config.max_total_bytes.checked_sub(base_without_token)
    else {
        state.warnings.push(format!(
            "Skipped @import `{}`: total byte budget ({}) exceeded.",
            found.raw_token, state.config.max_total_bytes
        ));
        return None;
    };

    let bounded = match state
        .safe_root
        .read_file_bounded(&rel_path, remaining_budget)
    {
        Ok(read) => read,
        Err(FsSafeError::NotFound { .. } | FsSafeError::NotADirectory { .. }) => {
            state.warnings.push(format!(
                "Skipped @import `{}`: `{rel_path}` not found.",
                found.raw_token
            ));
            return None;
        }
        Err(error) => {
            state
                .warnings
                .push(format!("Skipped @import `{}`: {error}.", found.raw_token));
            return None;
        }
    };

    if bounded.truncated {
        state.warnings.push(format!(
            "Skipped @import `{}`: `{rel_path}` exceeds total byte budget ({}).",
            found.raw_token, state.config.max_total_bytes
        ));
        return None;
    }

    let raw_content = match String::from_utf8(bounded.bytes) {
        Ok(text) => text,
        Err(error) => {
            state.warnings.push(format!(
                "Skipped @import `{}`: `{rel_path}` is not valid UTF-8 ({error}).",
                found.raw_token
            ));
            return None;
        }
    };

    let normalized_content = raw_content.replace("\r\n", "\n").replace('\r', "\n");
    let new_total = base_without_token.saturating_add(normalized_content.len());
    if new_total > state.config.max_total_bytes {
        state.warnings.push(format!(
            "Skipped @import `{}`: total byte budget ({}) exceeded.",
            found.raw_token, state.config.max_total_bytes
        ));
        return None;
    }

    state.used_bytes = new_total;
    state.expansions = state.expansions.saturating_add(1);

    let child_base_dir = parent_components(&rel_path);
    active_chain.push(rel_path);
    let expanded = expand_document(&normalized_content, &child_base_dir, active_chain, state);
    active_chain.pop();

    Some(expanded)
}

fn resolve_confined_import_rel(
    import_path: &str,
    base_dir_components: &[String],
    boundary: &WorkspaceBoundary,
) -> Result<String, String> {
    if import_path.is_empty() {
        return Err("empty import path".to_owned());
    }
    if import_path == "~" || import_path.starts_with('~') {
        return Err("import path outside workspace".to_owned());
    }
    if import_path.contains('\0') || import_path.contains('\\') {
        return Err("import path contains NUL or backslash".to_owned());
    }

    let candidate_path = Path::new(import_path);
    if candidate_path.is_absolute()
        || matches!(import_path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
    {
        let contained = boundary
            .resolve(candidate_path)
            .map_err(|error| error.to_string())?;
        let rel = forward_slash_display(&contained.relative);
        validate_relative_path(&rel).map_err(|error| error.to_string())?;
        return Ok(rel);
    }

    let mut resolved = base_dir_components.to_vec();
    for segment in import_path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    return Err("import path escapes workspace".to_owned());
                }
            }
            normal => resolved.push(normal.to_owned()),
        }
    }

    if resolved.is_empty() {
        return Err("import path resolves to workspace root directory".to_owned());
    }

    let joined = resolved.join("/");
    validate_relative_path(&joined).map_err(|error| error.to_string())?;
    Ok(joined)
}

enum MarkdownSegment<'src> {
    Text(&'src str),
    Code(&'src str),
}

fn match_fence_line(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start_matches(' ');
    let leading_spaces = line.len().saturating_sub(trimmed.len());
    if leading_spaces > 3 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|ch| *ch == first).count();
    (count >= 3).then_some((first, count))
}

fn split_markdown_segments(content: &str) -> Vec<MarkdownSegment<'_>> {
    let mut segments = Vec::new();
    let mut seg_start: usize = 0;
    let mut cursor: usize = 0;
    let mut active_fence: Option<(char, usize)> = None;

    for line_with_ending in content.split_inclusive('\n') {
        let line = line_with_ending
            .strip_suffix('\n')
            .unwrap_or(line_with_ending);
        let fence = match_fence_line(line);

        match (active_fence, fence) {
            (None, Some((fence_char, fence_len))) => {
                if cursor > seg_start {
                    if let Some(slice) = content.get(seg_start..cursor) {
                        segments.push(MarkdownSegment::Text(slice));
                    }
                }
                seg_start = cursor;
                active_fence = Some((fence_char, fence_len));
            }
            (Some((open_char, open_len)), Some((fence_char, fence_len)))
                if fence_char == open_char && fence_len >= open_len =>
            {
                let end = cursor.saturating_add(line_with_ending.len());
                if let Some(slice) = content.get(seg_start..end) {
                    segments.push(MarkdownSegment::Code(slice));
                }
                seg_start = end;
                active_fence = None;
            }
            _ => {}
        }

        cursor = cursor.saturating_add(line_with_ending.len());
    }

    if seg_start < content.len() {
        if let Some(tail) = content.get(seg_start..) {
            if active_fence.is_some() {
                segments.push(MarkdownSegment::Code(tail));
            } else {
                segments.push(MarkdownSegment::Text(tail));
            }
        }
    }

    segments
}

fn find_inline_code_spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut index: usize = 0;

    while index < bytes.len() {
        if bytes.get(index) != Some(&b'`') {
            index = index.saturating_add(1);
            continue;
        }
        let open_start = index;
        while bytes.get(index) == Some(&b'`') {
            index = index.saturating_add(1);
        }
        let tick_len = index.saturating_sub(open_start);

        let mut scan = index;
        let mut closed_end: Option<usize> = None;
        while scan < bytes.len() {
            if bytes.get(scan) != Some(&b'`') {
                scan = scan.saturating_add(1);
                continue;
            }
            let close_start = scan;
            while bytes.get(scan) == Some(&b'`') {
                scan = scan.saturating_add(1);
            }
            if scan.saturating_sub(close_start) == tick_len {
                closed_end = Some(scan);
                break;
            }
        }

        if let Some(end) = closed_end {
            spans.push((open_start, end));
            index = end;
        }
    }

    spans
}

fn is_inside_span(byte_pos: usize, spans: &[(usize, usize)]) -> bool {
    spans
        .iter()
        .any(|(start, end)| byte_pos >= *start && byte_pos < *end)
}

fn is_path_start(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '/' | '~' | '_' | '-')
}

fn is_trailing_punct(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\''
    )
}

fn find_line_imports(line: &str, code_spans: &[(usize, usize)]) -> Vec<ImportMatch> {
    let mut matches = Vec::new();
    let mut iter = line.char_indices().peekable();
    let mut prev_is_boundary = true;

    while let Some((byte_idx, ch)) = iter.next() {
        if ch != '@' {
            prev_is_boundary = ch == ' ' || ch == '\t';
            continue;
        }
        let at_boundary = prev_is_boundary;
        prev_is_boundary = false;

        if !at_boundary || is_inside_span(byte_idx, code_spans) {
            continue;
        }

        let Some(&(_, first_char)) = iter.peek() else {
            break;
        };
        if !is_path_start(first_char) {
            continue;
        }

        let token_start = byte_idx.saturating_add(1);
        let mut token_end = token_start;
        while let Some(&(next_idx, next_ch)) = iter.peek() {
            if next_ch == '\\' {
                let after_backslash = next_idx.saturating_add(1);
                if line.as_bytes().get(after_backslash) == Some(&b' ') {
                    iter.next();
                    iter.next();
                    token_end = after_backslash.saturating_add(1);
                    continue;
                }
            }
            if next_ch.is_whitespace() {
                break;
            }
            iter.next();
            token_end = next_idx.saturating_add(next_ch.len_utf8());
        }

        let Some(raw_path_slice) = line.get(token_start..token_end) else {
            continue;
        };
        let trimmed_path = raw_path_slice.trim_end_matches(is_trailing_punct);
        if trimmed_path.is_empty() {
            continue;
        }

        let end_byte = token_start.saturating_add(trimmed_path.len());
        let raw_token = line.get(byte_idx..end_byte).unwrap_or_default().to_owned();
        let unescaped_path = trimmed_path.replace("\\ ", " ");

        matches.push(ImportMatch {
            at_byte: byte_idx,
            end_byte,
            raw_token,
            unescaped_path,
        });
    }

    matches
}
