//! Lightweight extraction of POD documentation associated with named entities.
//!
//! `perl-parser` strips POD before building the AST, so we scan the raw source
//! ourselves. We only need a coarse model: find `=head*`/`=item` sections whose
//! heading names a subroutine, and record where each appears. The indexer, which
//! knows the precise package scope and source span of every definition, matches
//! a section to the definition that immediately follows it (see [`document`]).

/// A POD section whose heading names a subroutine.
pub struct Section {
    /// The subroutine name taken from the heading.
    pub name: String,
    /// Byte offset of the heading line in the source.
    pub offset: usize,
    /// The prose following the heading, trimmed.
    pub text: String,
    /// Whether a definition has already claimed this section.
    consumed: bool,
}

/// Parse POD `=head*`/`=item` sections from `source`, in order of appearance.
pub fn extract(source: &str) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut in_pod = false;
    let mut in_data_block = false;
    let mut pending: Option<(String, usize, Vec<String>)> = None;
    let mut offset = 0;

    for line in source.lines() {
        let line_start = offset;
        // `lines()` strips the line terminator; assume a single-byte `\n`.
        offset += line.len() + 1;

        if !in_pod {
            if pod_command(line).is_some() && !is_command(line, "cut") {
                in_pod = true;
            } else {
                continue;
            }
        }

        // We are inside a POD block.
        if is_command(line, "cut") {
            flush(&mut pending, &mut sections);
            in_pod = false;
            in_data_block = false;
            continue;
        }

        // A `=begin`/`=end` region is opaque data (e.g. raw HTML); ignore any
        // headings inside it.
        if is_command(line, "begin") {
            flush(&mut pending, &mut sections);
            in_data_block = true;
            continue;
        }
        if is_command(line, "end") {
            in_data_block = false;
            continue;
        }
        if in_data_block {
            continue;
        }

        if let Some(command) = pod_command(line) {
            // A new POD command ends the previous section's prose.
            flush(&mut pending, &mut sections);
            if let Some(name) = heading_name(command) {
                pending = Some((name, line_start, Vec::new()));
            }
            continue;
        }

        // Prose line: accumulate into the current section, if any.
        if let Some((_, _, body)) = pending.as_mut() {
            body.push(line.to_string());
        }
    }

    flush(&mut pending, &mut sections);
    sections
}

/// Find and consume the documentation for the subroutine `name` defined at byte
/// offset `def_start`. A POD section documents the definition it immediately
/// precedes, so we take the nearest not-yet-consumed section before `def_start`
/// and use it only when its heading names this subroutine. Consuming the section
/// prevents one heading from documenting several same-named definitions, and
/// requires callers to visit definitions in source order.
pub fn document(sections: &mut [Section], name: &str, def_start: usize) -> Option<String> {
    let nearest = sections
        .iter_mut()
        .filter(|s| s.offset < def_start && !s.consumed)
        .max_by_key(|s| s.offset)?;
    if nearest.name == name {
        nearest.consumed = true;
        Some(nearest.text.clone())
    } else {
        None
    }
}

fn flush(pending: &mut Option<(String, usize, Vec<String>)>, sections: &mut Vec<Section>) {
    if let Some((name, offset, body)) = pending.take() {
        let text = render_inline(&body.join("\n"));
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            sections.push(Section {
                name,
                offset,
                text: trimmed.to_string(),
                consumed: false,
            });
        }
    }
}

/// Cap on inline-code nesting depth. POD never nests this deeply; the limit only
/// guards against pathological input recursing far enough to overflow the stack.
/// Past it, the remaining text is emitted literally.
const MAX_DEPTH: usize = 64;

/// Render POD inline formatting codes (`B<>`, `C<>`, `I<>`, `L<>`, `E<>`, ...)
/// to plain text. Formatting is dropped and the content kept; for `L<text|link>`
/// the visible text is kept, and `E<>` escapes are decoded.
fn render_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    render_into(&chars, &mut out, 0);
    out
}

fn render_into(chars: &[char], out: &mut String, depth: usize) {
    let mut i = 0;
    while i < chars.len() {
        if let Some(consumed) = parse_inline_code(chars, i, out, depth) {
            i = consumed;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
}

/// If a POD inline code (`X<...>` or `X<< ... >>`) starts at `start`, render its
/// content into `out` and return the index just past it. Returns `None` if there
/// is no inline code at `start`, or if the nesting depth cap is reached.
fn parse_inline_code(
    chars: &[char],
    start: usize,
    out: &mut String,
    depth: usize,
) -> Option<usize> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let tag = *chars.get(start)?;
    // `X<<< ... >>>` uses N opening brackets and a closing run of N (with
    // surrounding whitespace stripped in that form).
    let open = inline_open(chars, start)?;
    let content_start = start + 1 + open;
    let close = find_close(chars, content_start, open, depth)?;

    let raw: String = chars[content_start..close].iter().collect();
    let content: Vec<char> = if open > 1 {
        raw.trim().chars().collect()
    } else {
        chars[content_start..close].to_vec()
    };

    match tag {
        'X' | 'Z' => {} // index entry / zero-width: produce nothing
        'E' => out.push_str(&decode_entity(&content.iter().collect::<String>())),
        'L' => render_into(link_text(&content), out, depth + 1),
        // B/C/I/F/S: keep the (recursively rendered) content, drop the markup.
        _ => render_into(&content, out, depth + 1),
    }
    Some(close + open)
}

/// Find the index of the run of `open` `>` characters that closes an inline
/// code whose content starts at `from`. The multi-angle form treats its content
/// as literal (no nesting). The single-angle form skips over any nested inline
/// code in full, so a `>` belonging to an inner code never closes the outer one.
/// Returns `None` once nesting exceeds [`MAX_DEPTH`], so pathological input
/// degrades to literal output rather than overflowing the stack.
fn find_close(chars: &[char], from: usize, open: usize, depth: usize) -> Option<usize> {
    if open > 1 {
        let mut i = from;
        while i + open <= chars.len() {
            if chars[i..i + open].iter().all(|&c| c == '>') {
                return Some(i);
            }
            i += 1;
        }
        return None;
    }

    if depth >= MAX_DEPTH {
        return None;
    }

    let mut i = from;
    while i < chars.len() {
        if let Some(nested_open) = inline_open(chars, i) {
            // Skip the nested code in full, including its own close run.
            let nested_close = find_close(chars, i + 1 + nested_open, nested_open, depth + 1)?;
            i = nested_close + nested_open;
        } else if chars[i] == '>' {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

/// If an inline code opens at `i`, return the number of opening `<` characters;
/// otherwise `None`.
fn inline_open(chars: &[char], i: usize) -> Option<usize> {
    let is_tag = matches!(
        chars.get(i),
        Some('B' | 'C' | 'I' | 'L' | 'E' | 'F' | 'S' | 'X' | 'Z')
    );
    if is_tag && chars.get(i + 1) == Some(&'<') {
        Some(chars[i + 1..].iter().take_while(|&&c| c == '<').count())
    } else {
        None
    }
}

/// The visible text of an `L<...>` link: the part before `|`, or the whole
/// target when there is no explicit text.
fn link_text(content: &[char]) -> &[char] {
    match content.iter().position(|&c| c == '|') {
        Some(bar) => &content[..bar],
        None => content,
    }
}

/// Decode the common named `E<...>` escapes; pass anything else through.
fn decode_entity(name: &str) -> String {
    match name {
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "verbar" => "|".to_string(),
        "sol" => "/".to_string(),
        "amp" => "&".to_string(),
        other => other.to_string(),
    }
}

/// If `line` is a POD directive (`=command ...`), return the part after the `=`.
/// A bare `=` or `=` followed by whitespace is not a directive.
fn pod_command(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('=')?;
    if rest.starts_with(|c: char| c.is_alphabetic()) {
        Some(rest)
    } else {
        None
    }
}

/// Whether `line` is the POD directive `=name`, matched on a word boundary so
/// that `=cut` matches but `=cutaway` does not.
fn is_command(line: &str, name: &str) -> bool {
    match pod_command(line) {
        Some(rest) => rest
            .strip_prefix(name)
            .is_some_and(|after| after.is_empty() || after.starts_with(char::is_whitespace)),
        None => false,
    }
}

/// Extract a subroutine name from a `head2`/`head3`/`item` heading. Returns
/// `None` for headings (like `head1 NAME`) that do not name a sub.
fn heading_name(command: &str) -> Option<String> {
    let mut parts = command.split_whitespace();
    let kind = parts.next()?;
    if !matches!(kind, "head2" | "head3" | "head4" | "item") {
        return None;
    }
    let target = parts.next()?;
    // Strip a trailing signature/argument list, e.g. `add($a, $b)` -> `add`.
    let name: String = target
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if is_sub_name(&name) {
        Some(name)
    } else {
        None
    }
}

fn is_sub_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Find the byte offset of `needle` in `source`, for locating a definition.
    fn at(source: &str, needle: &str) -> usize {
        source.find(needle).expect("needle present in source")
    }

    fn doc(source: &str, sections: &mut [Section], name: &str) -> Option<String> {
        let def = at(source, &format!("sub {name}"));
        document(sections, name, def)
    }

    #[test]
    fn renders_simple_formatting_codes() {
        assert_eq!(
            render_inline("use B<bold> and C<code>."),
            "use bold and code."
        );
        assert_eq!(render_inline("an I<emphasised> word"), "an emphasised word");
    }

    #[test]
    fn renders_link_visible_text() {
        assert_eq!(render_inline("see L<the docs|Foo::Bar>"), "see the docs");
        assert_eq!(render_inline("see L<Foo::Bar>"), "see Foo::Bar");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(render_inline("a E<lt>tagE<gt> here"), "a <tag> here");
    }

    #[test]
    fn handles_multi_angle_code() {
        assert_eq!(render_inline("code C<< $x >> >> here"), "code $x >> here");
    }

    #[test]
    fn renders_nested_codes() {
        assert_eq!(render_inline("C<B<x>> rest"), "x rest");
    }

    #[test]
    fn renders_multi_angle_code_nested_in_single_angle() {
        // The inner `>>` must not prematurely close the outer single-angle code.
        assert_eq!(render_inline("C<a C<< x >> b> rest"), "a x b rest");
    }

    #[test]
    fn deeply_nested_codes_do_not_overflow() {
        // Pathological nesting must degrade gracefully rather than recurse until
        // the stack overflows. Past the depth cap the markup is kept literally.
        let depth = 5000;
        let input = format!("{}x{}", "C<".repeat(depth), ">".repeat(depth));
        let rendered = render_inline(&input);
        assert!(rendered.contains('x'));
    }

    #[test]
    fn drops_index_and_zero_width_codes() {
        assert_eq!(render_inline("plainX<entry> text"), "plain text");
        assert_eq!(render_inline("Z<>no break"), "no break");
    }

    #[test]
    fn pod_documentation_is_rendered() {
        let source = "\
=head2 add

Adds with C<+> and returns L<the sum|perlop>.

=cut

sub add { }
";
        let mut sections = extract(source);
        assert_eq!(
            doc(source, &mut sections, "add").as_deref(),
            Some("Adds with + and returns the sum.")
        );
    }

    #[test]
    fn extracts_head2_sections() {
        let source = "\
=head2 add

Adds two numbers.

=cut

sub add { }
";
        let mut sections = extract(source);
        assert_eq!(
            doc(source, &mut sections, "add").as_deref(),
            Some("Adds two numbers.")
        );
    }

    #[test]
    fn strips_signature_from_heading() {
        let source = "\
=head2 multiply($a, $b)

Multiplies two numbers.

=cut

sub multiply { }
";
        let mut sections = extract(source);
        assert_eq!(
            doc(source, &mut sections, "multiply").as_deref(),
            Some("Multiplies two numbers.")
        );
    }

    #[test]
    fn ignores_head1_name_sections() {
        let source = "\
=head1 NAME

Calc - a calculator

=cut
";
        let sections = extract(source);
        assert!(sections.is_empty());
    }

    #[test]
    fn joins_multiline_prose() {
        let source = "\
=head2 add

Adds two numbers together
and returns the sum.

=cut

sub add { }
";
        let mut sections = extract(source);
        assert_eq!(
            doc(source, &mut sections, "add").as_deref(),
            Some("Adds two numbers together\nand returns the sum.")
        );
    }

    #[test]
    fn handles_item_lists() {
        let source = "\
=over

=item connect

Opens a connection.

=back

sub connect { }
";
        let mut sections = extract(source);
        assert_eq!(
            doc(source, &mut sections, "connect").as_deref(),
            Some("Opens a connection.")
        );
    }

    #[test]
    fn cut_directive_matches_on_word_boundary() {
        // A line like `=cutaway` is not the `=cut` directive, so it does not end
        // the POD block: a real heading after it is still parsed. (The unknown
        // command does end the preceding paragraph, per POD rules.)
        let source = "\
=head2 add

Real docs.

=cutaway

=head2 remove

Removes it.

=cut
";
        let sections = extract(source);
        // Both headings survive the `=cutaway` line (it does not end the block).
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].name, "add");
        assert_eq!(sections[0].text, "Real docs.");
        assert_eq!(sections[1].name, "remove");
        assert_eq!(sections[1].text, "Removes it.");
    }

    #[test]
    fn ignores_headings_inside_begin_end_block() {
        let source = "\
=begin html

=head2 preview

Not a real sub.

=end html

=cut

sub preview { }
";
        let mut sections = extract(source);
        assert_eq!(doc(source, &mut sections, "preview"), None);
    }

    #[test]
    fn same_named_subs_get_their_own_preceding_section() {
        let source = "\
=head2 add

Foo add.

=cut

package Foo;
sub add { }

=head2 add

Bar add.

=cut

package Bar;
sub add { }
";
        let mut sections = extract(source);
        let foo = at(source, "package Foo");
        let bar = at(source, "package Bar");
        assert_eq!(
            document(&mut sections, "add", foo).as_deref(),
            Some("Foo add.")
        );
        assert_eq!(
            document(&mut sections, "add", bar).as_deref(),
            Some("Bar add.")
        );
    }

    #[test]
    fn unrelated_preceding_section_does_not_attach() {
        // A `helper` section far above does not document a later same-named sub
        // that has its own intervening definition without POD.
        let source = "\
=head2 helper

Main helper.

=cut

sub helper { }

sub other_helper { }
";
        let mut sections = extract(source);
        // `other_helper` is preceded by the `helper` section, but the names
        // differ, so no documentation is attached.
        let def = at(source, "sub other_helper");
        assert_eq!(document(&mut sections, "other_helper", def), None);
    }
}
