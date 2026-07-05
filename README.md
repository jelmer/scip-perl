# scip-perl

A [SCIP](https://github.com/sourcegraph/scip) (Source Code Intelligence
Protocol) index generator for Perl, written in Rust. It parses Perl source with
the [`perl-parser`](https://crates.io/crates/perl-parser) crate and emits a SCIP
index using the [`scip`](https://crates.io/crates/scip) crate. The resulting
`index.scip` powers code navigation (go-to-definition, find-references) on
platforms that consume SCIP, such as Sourcegraph.

## Usage

```sh
# Index the current directory, writing index.scip
scip-perl

# Index specific files or directories
scip-perl lib/ bin/script.pl -o out.scip \
    --package-name My-Dist --package-version 1.23
```

Directories are searched recursively for `.pl`, `.pm`, `.t`, `.xs`, `.pod` and
`.PL` files (extensions are matched case-insensitively), plus any file named
`cpanfile`. Files that fail to parse are reported as warnings and skipped; the
exit status is non-zero if any file failed.

The distribution name and version recorded in symbols default to those in a
`META.json` or `META.yml` (or their `MYMETA` variants) at the project root, if
present. `--package-name`/`--package-version` override the metadata; when
neither is available the defaults are `perl-project` and `0.0.0`.

## What gets indexed

| Construct | SCIP symbol | Roles emitted |
|-----------|-------------|---------------|
| `package Foo::Bar` | `Foo/Bar/` (namespace) | definition |
| `class Foo` (5.38+) | `Foo/` (class) | definition |
| `:isa(Parent)` | `Parent/` | reference |
| `sub name` / `method name` | `Foo/name().` (method) | definition |
| signature parameters | `local <n>` | definition + write at declaration, read at use |
| `my`/`state` variables | `local <n>` | definition + write at declaration, read at use |
| `our`/`local` variables | `Foo/$name.` (term) | definition + write at declaration |
| `field $x` (5.38+) | `Foo/$x.` (field) | definition + write |
| `use constant NAME` | `Foo/NAME().` (constant) | definition |
| function calls | resolved to the calling, qualified or imported package | reference |
| `Class->method` | resolved to the bareword class | reference |
| `$self`/`$class`/`$proto->method` | resolved to the enclosing package | reference |
| `$obj->method` | resolved when `$obj` was assigned from `Class->...`, else current package | reference |
| `use Module` | `Module/` (namespace) | import |
| `use Module qw(name)` | call to `name` resolved to `Module` | reference |
| `MODULE = Foo` (XS) | `Foo/` (namespace) | import |
| `PACKAGE = Foo::Bar` (XS) | `Foo/Bar/` (namespace) | definition |
| XSUB `foo_add(...)` under `PREFIX = foo_` | `Foo/Bar/add().` (method) | definition |

Symbols use the `scip-perl` scheme and the `cpan` package manager. The package
name and version come from distribution metadata or the command line (see
Usage).

A contiguous block of `#` comment lines directly above a definition is attached
to its symbol as documentation, so it surfaces in hover panels. If there is no
such block, a matching POD section (`=head2`/`=head3`/`=head4`/`=item NAME`)
is used as a fallback.

Definitions also carry their full source span (`enclosing_range`) and nested
symbols record their parent (`enclosing_symbol`), so class members and methods
form a hierarchy that drives document outline and folding.

## Limitations

Perl is notoriously hard to analyse statically. This indexer is deliberately
lightweight and does not attempt full type inference:

- Method calls on a variable receiver (`$obj->method`) are resolved only when
  the variable was assigned from a class method (`my $obj = Foo->new`); the
  result is assumed to be an instance of that class, which is a heuristic that a
  non-constructor class method can defeat. Receivers whose class cannot be
  inferred fall back to the current package. Calls on a bareword class
  (`Foo->method`) and on the conventional invocants `$self`/`$class`/`$proto`
  are always resolved.
- Imports are resolved through explicit lists (`use Module qw(name)`); symbols
  brought in by a module's default exports are not, since that needs the
  module's `@EXPORT` at runtime.
- POD documents the subroutine it immediately precedes: a `=head2`/`=item`
  heading attaches to the next definition whose name it matches. Prose not under
  a name-matching heading is not associated with any symbol. Inline formatting
  codes (`B<>`, `C<>`, `I<>`, `L<>`, `E<>`, ...) are rendered to plain text.
- XS files are parsed line by line: only `MODULE`/`PACKAGE`/`PREFIX` directives
  and XSUB declarations (a return type followed by `name(args)`) are recognised.
  The C portion is ignored, so references from C code to Perl symbols and vice
  versa are not indexed. XSUB names are exported under the enclosing PACKAGE
  with the current PREFIX stripped, matching how `xsubpp` names the resulting
  Perl subs.

## Development

```sh
cargo test
cargo clippy --all-targets
cargo fmt
```
