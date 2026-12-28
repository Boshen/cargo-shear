//! Parses Rust source files to extract imports and file paths.
//! Uses `ra_ap_syntax` for parsing Rust and `pulldown-cmark` for doc comments.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "Hundreds of SyntaxKind variants, matching on '_' is the best option"
)]

use std::{
    io,
    path::{Component, Path as StdPath, PathBuf},
};

use compact_str::CompactString;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use ra_ap_syntax::{
    AstNode, AstToken, Edition, NodeOrToken, SourceFile, SyntaxKind, SyntaxNode, SyntaxToken,
    WalkEvent,
    ast::{
        AnyComment, Attr, CommentShape, ExternCrate, HasAttrs, HasModuleItem, HasName, MacroCall,
        MacroRules, Meta, Module, Path, String as AstString, TokenTree, Use, UseTree,
    },
};
use rustc_hash::FxHashSet;

use crate::util::read_to_string;

/// Everything `SourceParser` extracts from one Rust source file.
#[derive(Debug, Default)]
pub struct ParsedSource {
    /// External-crate names this file imports (deduplicated, normalised to import form).
    /// `CompactString` inlines names up to 24 bytes, so most crate names avoid a heap
    /// allocation entirely.
    pub imports: FxHashSet<CompactString>,

    /// Files referenced by `mod`/`include!`/`#[path = "..."]`, used to compute reachability.
    pub paths: FxHashSet<PathBuf>,

    /// True when the file contains no items — only whitespace and/or comments.
    pub is_empty: bool,

    /// True when the file contains `#[test]` or `#[cfg(test)]` somewhere in its tree.
    pub has_tests: bool,

    /// True when the file contains executable doc tests (Rust code blocks in doc
    /// comments, excluding ones tagged `ignore`).
    pub has_doctests: bool,
}

impl ParsedSource {
    /// Read `path` from disk and parse it. `is_entry_point` toggles entry-point
    /// behaviour for `mod` resolution (see [`SourceParser::new`]).
    pub fn from_path(path: &StdPath, is_entry_point: bool) -> io::Result<Self> {
        let source = read_to_string(path)?;
        Ok(SourceParser::parse(&source, Some(path), is_entry_point))
    }

    /// Parse `source` directly. Treats `path` as an entry point — for
    /// non-entry-point parsing in tests, use [`from_path_test`](Self::from_path_test).
    pub fn from_str(source: &str, path: &StdPath) -> Self {
        SourceParser::parse(source, Some(path), true)
    }

    /// Test-only constructor that lets the caller choose `is_entry_point` explicitly.
    #[cfg(test)]
    pub fn from_path_test(source: &str, path: &StdPath, is_entry_point: bool) -> Self {
        SourceParser::parse(source, Some(path), is_entry_point)
    }
}

struct SourceParser {
    result: ParsedSource,

    /// Directory containing the file being parsed; resolves `include!("...")`
    /// arguments (always relative to the file).
    parent: Option<PathBuf>,

    /// Directory `mod foo;` declarations resolve against. Differs from `parent`
    /// for non-entry-point files (see [`new`](Self::new)).
    module: Option<PathBuf>,

    /// All doc-comment text concatenated as markdown, deferred and parsed in
    /// `parse_markdown` once the syntax walk finishes.
    markdown: String,
}

impl SourceParser {
    fn new(path: Option<&StdPath>, is_entry_point: bool) -> Self {
        let parent = path.and_then(|path| path.parent()).map(StdPath::to_path_buf);

        // For an entry point (lib.rs, main.rs, build.rs) `mod foo;` resolves to
        // a sibling next to the file. For any other file `foo.rs`, `mod bar;`
        // resolves into a sibling directory `foo/bar.rs` — except for the
        // special case `mod.rs`, which behaves like an entry point.
        let module = path.and_then(|path| {
            let parent = path.parent()?;

            if is_entry_point {
                return Some(parent.to_path_buf());
            }

            match path.file_stem().and_then(|stem| stem.to_str()) {
                Some("mod") | None => Some(parent.to_path_buf()),
                Some(stem) => Some(parent.join(stem)),
            }
        });

        Self { result: ParsedSource::default(), parent, module, markdown: String::new() }
    }

    fn parse(source: &str, path: Option<&StdPath>, is_entry_point: bool) -> ParsedSource {
        let mut parser = Self::new(path, is_entry_point);

        let tree = SourceFile::parse(source, Edition::CURRENT);
        let tree = tree.tree();

        // "Empty" = no top-level items; any whitespace/comments around an
        // otherwise empty file shouldn't promote it to non-empty.
        parser.result.is_empty = tree.items().next().is_none();

        parser.walk(tree.syntax());

        parser.parse_markdown();
        parser.result
    }

    fn parse_markdown(&mut self) {
        if self.markdown.is_empty() {
            return;
        }

        let mut current: Option<String> = None;

        let markdown = std::mem::take(&mut self.markdown);
        for event in Parser::new(&markdown) {
            match event {
                Event::Start(Tag::CodeBlock(kind)) => {
                    let (is_rust, is_executable) = match kind {
                        CodeBlockKind::Indented => (true, true),
                        CodeBlockKind::Fenced(info) => Self::parse_code_block_info(&info),
                    };

                    if is_rust {
                        current = Some(String::new());
                    }
                    if is_executable {
                        self.result.has_doctests = true;
                    }
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(code) = current.take()
                        && !code.trim().is_empty()
                    {
                        let snippet = SourceFile::parse(&code, Edition::CURRENT);
                        // `#[test]` in an example is not a unit test of this target.
                        let has_tests = self.result.has_tests;
                        self.walk(snippet.tree().syntax());
                        self.result.has_tests = has_tests;
                    }
                }
                Event::Text(text) => {
                    if let Some(code) = &mut current {
                        for line in text.lines() {
                            if !code.is_empty() {
                                code.push('\n');
                            }

                            code.push_str(Self::strip_hidden_prefix(line));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether a fenced code block holds Rust, and whether rustdoc tests it.
    /// The tags and separators are the ones rustdoc accepts.
    fn parse_code_block_info(info: &str) -> (bool, bool) {
        let mut tags = info.split([',', ' ', '\t']).filter(|tag| !tag.is_empty()).peekable();
        if tags.peek().is_none() {
            return (true, true);
        }

        let mut is_rust = false;
        let mut is_ignored = false;
        for tag in tags {
            match tag {
                "ignore" => {
                    is_rust = true;
                    is_ignored = true;
                }
                "rust" | "no_run" | "should_panic" | "compile_fail" | "test_harness"
                | "standalone_crate" => is_rust = true,
                // `edition2024`, and `ignore-wasm32` for blocks that only some targets skip
                _ if tag.starts_with("edition") || tag.starts_with("ignore-") => is_rust = true,
                _ => {}
            }
        }

        (is_rust, is_rust && !is_ignored)
    }

    /// Strip what rustdoc strips from a line of an example: the marker of a
    /// hidden line (`# use foo;`) or an escape (`##`), but not `#[attr]`.
    fn strip_hidden_prefix(line: &str) -> &str {
        match line.trim().strip_prefix('#') {
            Some(rest) if rest.is_empty() || rest.starts_with([' ', '#']) => rest,
            _ => line,
        }
    }

    /// Preorder walk over `root`, tracking `use`-statement nesting so `visit_path`
    /// can cheaply skip paths inside `use` trees (they're already collected by
    /// `visit_use`) instead of walking ancestors on every PATH node.
    fn walk(&mut self, root: &SyntaxNode) {
        let mut use_depth = 0u32;
        for event in root.preorder_with_tokens() {
            match event {
                WalkEvent::Enter(element) => {
                    if let NodeOrToken::Node(node) = &element
                        && node.kind() == SyntaxKind::USE
                    {
                        use_depth += 1;
                    }
                    self.visit(element, use_depth > 0);
                }
                WalkEvent::Leave(NodeOrToken::Node(node)) if node.kind() == SyntaxKind::USE => {
                    use_depth -= 1;
                }
                WalkEvent::Leave(_) => {}
            }
        }
    }

    fn visit(&mut self, element: NodeOrToken<SyntaxNode, SyntaxToken>, in_use: bool) {
        match element {
            NodeOrToken::Node(node) => self.visit_node(&node, in_use),
            NodeOrToken::Token(token) => self.visit_token(token),
        }
    }

    fn visit_node(&mut self, node: &SyntaxNode, in_use: bool) {
        match node.kind() {
            SyntaxKind::USE => self.visit_use(node),
            SyntaxKind::EXTERN_CRATE => self.visit_extern_crate(node),
            SyntaxKind::PATH if !in_use => self.visit_path(node),
            SyntaxKind::MACRO_CALL => self.visit_macro_call(node),
            SyntaxKind::MACRO_RULES => self.visit_macro_rules(node),
            SyntaxKind::ATTR => self.visit_attribute(node),
            SyntaxKind::MODULE => self.visit_module(node),
            _ => {}
        }
    }

    fn visit_token(&mut self, token: SyntaxToken) {
        if matches!(
            token.kind(),
            SyntaxKind::COMMENT | SyntaxKind::INNER_DOC_COMMENT | SyntaxKind::OUTER_DOC_COMMENT
        ) {
            self.visit_comment(token);
        }
    }

    fn visit_use(&mut self, node: &SyntaxNode) {
        if let Some(use_tree) = Use::cast(node.clone()).and_then(|use_item| use_item.use_tree()) {
            self.collect_use_tree(&use_tree);
        }
    }

    fn visit_extern_crate(&mut self, node: &SyntaxNode) {
        if let Some(name_ref) =
            ExternCrate::cast(node.clone()).and_then(|extern_crate| extern_crate.name_ref())
        {
            self.add_import(name_ref.text().as_ref());
        }
    }

    fn visit_path(&mut self, node: &SyntaxNode) {
        // Paths inside `use` statements are skipped by the caller (`walk` tracks
        // `use` nesting) since `visit_use` already collects them.
        // Qualified paths are nested `PATH` nodes, so only collect the outermost
        // one instead of probing the same leading import for every qualifier.
        if node.parent().is_some_and(|parent| parent.kind() == SyntaxKind::PATH) {
            return;
        }

        if let Some(path) = Path::cast(node.clone()) {
            self.collect_path(&path);
        }
    }

    fn visit_macro_call(&mut self, node: &SyntaxNode) {
        let Some(macro_call) = MacroCall::cast(node.clone()) else { return };

        if let Some(path) = macro_call.path() {
            self.collect_path(&path);
        }

        if let Some(token_tree) = macro_call.token_tree() {
            self.collect_token_tree(&token_tree);
        }

        self.collect_macro_call(&macro_call);
    }

    fn visit_macro_rules(&mut self, node: &SyntaxNode) {
        if let Some(token_tree) =
            MacroRules::cast(node.clone()).and_then(|macro_rules| macro_rules.token_tree())
        {
            self.collect_token_tree(&token_tree);
        }
    }

    fn visit_attribute(&mut self, node: &SyntaxNode) {
        let Some(attr) = Attr::cast(node.clone()) else { return };
        let Some(meta) = attr.meta() else { return };

        // Detect #[test] and #[cfg(test)] / #[cfg_attr(test, ...)]
        match &meta {
            Meta::CfgMeta(_) | Meta::CfgAttrMeta(_) => {
                let has_test_token = meta
                    .syntax()
                    .descendants_with_tokens()
                    .filter_map(NodeOrToken::into_token)
                    .any(|token| token.kind() == SyntaxKind::IDENT && token.text() == "test");
                if has_test_token {
                    self.result.has_tests = true;
                }
            }
            _ if meta.path().is_some_and(|path| path.to_string() == "test") => {
                self.result.has_tests = true;
            }
            _ => {}
        }

        self.collect_meta_imports(&meta);
    }

    /// Walk a `Meta` for path imports inside its token tree, recursing through
    /// `cfg_attr(cond, inner)` and `unsafe(inner)` wrappers so paths like
    /// `#[cfg_attr(feature = "x", derive(serde::Serialize))]` are picked up.
    fn collect_meta_imports(&mut self, meta: &Meta) {
        match meta {
            Meta::TokenTreeMeta(tt_meta) => {
                if let Some(token_tree) = tt_meta.token_tree() {
                    self.collect_token_tree(&token_tree);

                    // Special casing for known attributes
                    if tt_meta.path().is_some_and(|path| path.to_string() == "serde") {
                        self.collect_serde_attribute(&token_tree);
                    }
                }
            }
            Meta::CfgAttrMeta(cfg_attr_meta) => {
                for inner in cfg_attr_meta.metas() {
                    self.collect_meta_imports(&inner);
                }
            }
            Meta::UnsafeMeta(unsafe_meta) => {
                if let Some(inner) = unsafe_meta.meta() {
                    self.collect_meta_imports(&inner);
                }
            }
            _ => {}
        }
    }

    fn visit_module(&mut self, node: &SyntaxNode) {
        // Nested modules will already be handled by `collect_module`
        if node
            .ancestors()
            .any(|ancestor| ancestor.kind() == SyntaxKind::MODULE && ancestor != *node)
        {
            return;
        }

        let Some(module) = Module::cast(node.clone()) else { return };
        let module_dir = self.module.clone();
        let path_dir = self.parent.clone();
        self.collect_module(&module, module_dir.as_deref(), path_dir.as_deref());
    }

    fn visit_comment(&mut self, token: SyntaxToken) {
        let Some(comment) = AnyComment::cast(token) else { return };
        if comment.doc_kind().is_none() {
            return;
        }

        for line in comment.text().lines() {
            let line = match comment.shape() {
                CommentShape::Line => line.trim_start(),
                CommentShape::Block => line.trim_start().trim_start_matches('*').trim_start(),
            };

            self.markdown.push_str(line);
            self.markdown.push('\n');
        }

        self.markdown.push('\n');
    }

    /// Walk an arbitrary `TokenTree` (e.g. macro arguments) for paths and
    /// imports. If the contents look like Rust (`use`/`extern`/`mod`), also
    /// re-parse them so things like `lazy_static! { use foo; }` get visited.
    fn collect_token_tree(&mut self, token_tree: &TokenTree) {
        let tokens: Vec<_> = token_tree
            .syntax()
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|token| !token.kind().is_trivia())
            .collect();

        // Re-parse inner content as Rust.
        let needs_reparse = tokens.iter().any(|token| {
            matches!(token.kind(), SyntaxKind::USE_KW | SyntaxKind::EXTERN_KW | SyntaxKind::MOD_KW)
        });

        if needs_reparse {
            let text = token_tree.syntax().text().to_string();
            let text = text
                .strip_prefix(['{', '(', '['])
                .and_then(|text| text.strip_suffix(['}', ')', ']']))
                .unwrap_or(&text);

            if !text.is_empty() {
                let parsed = SourceFile::parse(text, Edition::CURRENT);
                self.walk(parsed.tree().syntax());
            }
        }

        // A macro body keeps its attributes as plain tokens, so a
        // `#[serde(with = "...")]` inside one never reaches `collect_meta_imports`.
        // Here the `serde` ident is part of the stream, unlike an attribute's own path.
        if tokens.iter().any(|token| token.kind() == SyntaxKind::IDENT && token.text() == "serde") {
            self.collect_serde_attribute(token_tree);
        }

        self.collect_path_imports(&tokens);
    }

    /// Scan a flat token stream for `::` operators and recover the leading
    /// path segment as an import. Used inside macro bodies where there's no
    /// AST to inspect.
    fn collect_path_imports(&mut self, tokens: &[SyntaxToken]) {
        for (index, token) in tokens.iter().enumerate() {
            // Look for `::` to find path expressions
            if token.kind() == SyntaxKind::COLON2
                || (token.kind() == SyntaxKind::COLON
                    && tokens.get(index + 1).is_some_and(|next| next.kind() == SyntaxKind::COLON))
            {
                self.collect_path_import(tokens, index);
            }
        }
    }

    /// Collect path import
    /// - `foo::bar::baz`
    /// - `::foo::bar::baz`
    fn collect_path_import(&mut self, tokens: &[SyntaxToken], index: usize) {
        let prev = tokens.get(index.wrapping_sub(1));

        if let Some(prev) = prev.filter(|token| token.kind() == SyntaxKind::IDENT) {
            // Relative path: `foo::bar`
            let before_prev = tokens.get(index.wrapping_sub(2));

            let is_continuation = before_prev.is_some_and(|token| {
                token.kind() == SyntaxKind::COLON2
                    || (token.kind() == SyntaxKind::COLON
                        && tokens
                            .get(index.wrapping_sub(3))
                            .is_some_and(|token| token.kind() == SyntaxKind::COLON))
            });

            if !is_continuation {
                self.add_import(prev.text());
            }
        } else {
            // Absolute path: `::foo::bar`
            let next_index =
                if tokens[index].kind() == SyntaxKind::COLON2 { index + 1 } else { index + 2 };

            if let Some(next) =
                tokens.get(next_index).filter(|token| token.kind() == SyntaxKind::IDENT)
            {
                self.add_import(next.text());
            }
        }
    }

    /// Collect imports from a `use` tree.
    /// - `use foo::bar` -> `foo`
    /// - `use foo::bar::baz` -> `foo`
    /// - `use {foo, bar}` -> `foo`, `bar`
    /// - `use foo::{bar, baz}` -> `foo`
    fn collect_use_tree(&mut self, tree: &UseTree) {
        if let Some(path) = tree.path() {
            if let Some(name_ref) = path.segments().next().and_then(|segment| segment.name_ref()) {
                self.add_import(name_ref.text().as_ref());
            }

            return;
        }

        // Recurse into sub trees.
        if let Some(use_tree_list) = tree.use_tree_list() {
            for subtree in use_tree_list.use_trees() {
                self.collect_use_tree(&subtree);
            }
        }
    }

    /// Collect imports from a path in code.
    /// - `foo::bar()` -> `foo`
    /// - `foo::Bar::new()` -> `foo`
    fn collect_path(&mut self, path: &Path) {
        // Single segment paths can't be external crates
        if path.qualifier().is_some()
            && path.segment().is_some()
            && let Some(name_ref) = path.first_segment().and_then(|segment| segment.name_ref())
        {
            self.add_import(name_ref.text().as_ref());
        }
    }

    /// Collect from serde attributes:
    /// - `#[serde(with = "serde_regex")]` -> `serde_regex`
    /// - `#[serde(crate = "rocket::serde")]` -> `rocket`
    /// - `#[serde(with = "::serde_with::rust::double_option")]` -> `serde_with`
    fn collect_serde_attribute(&mut self, token_tree: &TokenTree) {
        let tokens: Vec<_> = token_tree
            .syntax()
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|token| !token.kind().is_trivia())
            .collect();

        for window in tokens.windows(3) {
            let [key, eq, string] = window else { continue };

            // `crate` is a keyword, so need to handle both kinds.
            if key.kind() != SyntaxKind::CRATE_KW
                && (key.kind() != SyntaxKind::IDENT || !Self::is_serde_attribute_key(key.text()))
            {
                continue;
            }

            if eq.kind() != SyntaxKind::EQ {
                continue;
            }

            if let Some(string) = AstString::cast(string.clone())
                && let Ok(string) = string.value()
                && let Some(import) = string.split("::").find(|s| !s.is_empty())
            {
                self.add_import(import);
            }
        }
    }

    fn is_serde_attribute_key(key: &str) -> bool {
        matches!(key, "with" | "deserialize_with" | "serialize_with" | "crate" | "remote")
    }

    /// Collect from macro calls:
    /// - `include!("foo.rs")` -> `foo.rs`
    /// - `include_proto!("../proto.rs")` -> `../proto.rs`
    fn collect_macro_call(&mut self, macro_call: &MacroCall) {
        let Some(parent) = &self.parent else { return };
        let Some(token_tree) = macro_call.token_tree() else { return };

        for token in token_tree
            .syntax()
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|token| token.kind() == SyntaxKind::STRING)
            .filter_map(AstString::cast)
        {
            let Ok(value) = token.value() else { continue };
            if !value.ends_with(".rs") {
                continue;
            }

            self.result.paths.insert(normalize(&parent.join(value.as_ref())));
        }
    }

    /// Collect from module:
    /// - `mod foo;` -> `foo.rs`, `foo/mod.rs`
    /// - `mod foo { mod bar; }` -> `foo/bar.rs`, `foo/bar/mod.rs`
    fn collect_module(
        &mut self,
        module: &Module,
        module_dir: Option<&StdPath>,
        path_dir: Option<&StdPath>,
    ) {
        let Some(ident) = module.name() else { return };
        let text = ident.text();
        let name = text.strip_prefix("r#").unwrap_or(text);

        let paths: Vec<_> =
            module.attrs().flat_map(|attr| Self::extract_path_attr(&attr)).collect();

        // Inline module:
        // `mod foo { ... }`
        if let Some(item_list) = module.item_list() {
            self.add_module_path(name, module_dir);

            // Add explicit #[path = "..."] paths
            for path in &paths {
                if StdPath::new(path)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rs"))
                {
                    self.add_explicit_path(path, path_dir);
                }
            }

            // Recurse into child modules:
            // `mod foo { mod bar; }` -> `foo/bar.rs`
            // `#[path = "x"] mod foo { mod bar; }` -> `x/bar.rs`
            let subdir = paths.first().map_or(name, String::as_str);
            let subdir = subdir.strip_suffix(".rs").unwrap_or(subdir);

            let next_module_dir = module_dir.unwrap_or_else(|| StdPath::new("")).join(subdir);
            let next_path_dir = path_dir.unwrap_or_else(|| StdPath::new("")).join(subdir);

            for item in item_list.items() {
                if let Some(child) = Module::cast(item.syntax().clone()) {
                    self.collect_module(&child, Some(&next_module_dir), Some(&next_path_dir));
                }
            }

            return;
        }

        // External module:
        // `mod foo;`

        // Add explicit #[path = "..."] paths
        for path in &paths {
            self.add_explicit_path(path, path_dir);
        }

        // Add default paths unless there's an unconditional #[path = "..."]
        // (cfg_attr paths are conditional, so we still need defaults for those)
        let has_path_attr = module.attrs().any(|attr| {
            let Some(Meta::KeyValueMeta(meta)) = attr.meta() else { return false };
            meta.path().is_some_and(|path| path.to_string() == "path") && meta.expr().is_some()
        });

        if !has_path_attr {
            self.add_module_path(name, module_dir);
        }
    }

    /// Pull every `path = "..."` value out of an `#[...]` attribute. Multiple
    /// hits per attribute are possible for `#[cfg_attr(..., path = "..." )]`
    /// stacks. Returned in source order.
    fn extract_path_attr(attr: &Attr) -> Vec<String> {
        let mut paths = vec![];

        let mut tokens = attr
            .syntax()
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|token| !token.kind().is_trivia())
            .peekable();

        while let Some(token) = tokens.next() {
            if token.kind() == SyntaxKind::IDENT
                && token.text() == "path"
                && tokens.next_if(|next| next.kind() == SyntaxKind::EQ).is_some()
                && let Some(value) = tokens.next_if(|next| next.kind() == SyntaxKind::STRING)
                && let Some(string) = AstString::cast(value)
                && let Ok(value) = string.value()
            {
                paths.push(value.to_string());
            }
        }

        paths
    }

    fn add_import(&mut self, import: &str) {
        if import.is_empty() {
            return;
        }

        // `crate`/`super`/`self`/`std` aren't external crates we'd ever want to track.
        if Self::is_known_import(import) {
            return;
        }

        // Strip the raw-identifier prefix (`r#async` → `async`) so it matches the
        // Cargo dependency name.
        let clean = import.strip_prefix("r#").unwrap_or(import);

        // External crate names start with a lowercase letter or underscore by
        // convention. Use this to filter out type names like `Foo::bar()`.
        if !clean.as_bytes().first().is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
        {
            return;
        }

        self.result.imports.insert(clean.into());
    }

    fn is_known_import(import: &str) -> bool {
        matches!(import, "crate" | "super" | "self" | "std")
    }

    /// Record both possible on-disk locations Cargo will look for a `mod foo;`
    /// declaration: `foo.rs` and `foo/mod.rs`. The unlinked-files pass treats
    /// any of those paths as "linked" if it actually exists.
    fn add_module_path(&mut self, name: &str, dir: Option<&StdPath>) {
        let Some(module) = &self.module else { return };

        let name = name.strip_prefix("r#").unwrap_or(name);
        let base = dir.map_or_else(|| module.clone(), |dir| module.join(dir));

        self.result.paths.insert(base.join(format!("{name}.rs")));
        self.result.paths.insert(base.join(name).join("mod.rs"));
    }

    /// Record the file pointed at by an explicit `#[path = "..."]` attribute.
    /// Joined onto `dir` (or the file's parent if `dir` is `None`).
    fn add_explicit_path(&mut self, path: &str, dir: Option<&StdPath>) {
        let Some(parent) = &self.parent else { return };

        let base = dir.unwrap_or(parent);
        self.result.paths.insert(normalize(&base.join(path)));
    }
}

/// Resolve `.` and `..` components without touching the file system, so that
/// `src/../tests/unit/smoke.rs` names the same file as `tests/unit/smoke.rs`
/// found by the workspace walk. A relative path keeps its leading `.` or `..`.
fn normalize(path: &StdPath) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir if normalized.as_os_str().is_empty() => normalized.push(component),
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::CurDir | Component::ParentDir) | None => {
                    normalized.push(component);
                }
            },
            component => normalized.push(component),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn collects_imports_from_doc_rust_block() {
        let source = r#"
        /// Parses URLs.
        ///
        /// ```rust
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// println!("{}", url);
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn collects_imports_from_doc_block_with_attribute() {
        let source = r"
        /// ```rust
        /// # use async_trait::async_trait;
        /// #[async_trait]
        /// trait HttpClient {
        ///     async fn send(request: Request);
        /// }
        /// ```
        fn example() {}
        ";

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["async_trait".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn collects_imports_from_statement_based_doctest() {
        let source = r#"
        /// ```rust
        /// let value = serde_json::json!({"key": "value"});
        /// let serialized = serde_json::to_string(&value).unwrap();
        /// ```
        fn example() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["serde_json".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn non_executable_doctest_ignore() {
        let source = r#"
        /// ```ignore
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(!parsed.has_doctests);
    }

    #[test]
    fn doctest_no_run() {
        let source = r#"
        /// ```no_run
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn doctest_compile_fail() {
        let source = r#"
        /// ```compile_fail
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn doctest_tags_match_rustdoc() {
        for (info, is_rust, has_doctests) in [
            ("rust no_run", true, true),
            ("rust, no_run", true, true),
            ("edition2021", true, true),
            ("compile_fail,E0277", true, true),
            ("test_harness", true, true),
            ("standalone_crate", true, true),
            ("ignore-wasm32", true, true),
            ("rust ignore", true, false),
            ("text", false, false),
            ("toml title", false, false),
        ] {
            let source =
                format!("/// ```{info}\n/// url::Url::parse(\"\");\n/// ```\nfn demo() {{}}");
            let parsed = ParsedSource::from_str(&source, Path::new("lib.rs"));
            assert_eq!(parsed.imports.contains("url"), is_rust, "{info}");
            assert_eq!(parsed.has_doctests, has_doctests, "{info}");
        }
    }

    #[test]
    fn doctest_keeps_attributes_and_strips_hidden_lines() {
        let source = r#"
        /// ```
        /// #[derive(serde::Serialize)]
        /// struct Hash {
        ///     #[serde(with = "hex::serde")]
        ///     bytes: Vec<u8>,
        /// }
        /// # fn hidden() {
        ///     # url::Url::parse("");
        /// #
        /// # }
        /// ##[tokio::main]
        /// async fn main() {}
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.imports,
            FxHashSet::from_iter(["serde".into(), "hex".into(), "url".into(), "tokio".into()])
        );
    }

    #[test]
    fn test_in_doctest_is_not_a_unit_test() {
        let source = "
        /// ```
        /// #[test]
        /// fn works() {}
        /// ```
        fn demo() {}
        ";

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.has_doctests);
        assert!(!parsed.has_tests);
    }

    #[test]
    fn executable_doctest_should_panic() {
        let source = r#"
        /// ```should_panic
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn executable_doctest_empty_fence() {
        let source = r#"
        /// ```
        /// # use url::Url;
        /// let url = Url::parse("https://example.com").unwrap();
        /// ```
        fn demo() {}
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(parsed.imports, FxHashSet::from_iter(["url".into()]));
        assert!(parsed.has_doctests);
    }

    #[test]
    fn collects_paths_modules() {
        let source = r"
            mod foo;
            pub mod bar;
            mod r#box;

            mod inline {
                mod child;
            }

            mod a { mod b { mod c { mod d; } } }
        ";

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // foo
                PathBuf::from("foo.rs"),
                PathBuf::from("foo/mod.rs"),
                // bar
                PathBuf::from("bar.rs"),
                PathBuf::from("bar/mod.rs"),
                // box
                PathBuf::from("box.rs"),
                PathBuf::from("box/mod.rs"),
                // inline
                PathBuf::from("inline.rs"),
                PathBuf::from("inline/mod.rs"),
                PathBuf::from("inline/child.rs"),
                PathBuf::from("inline/child/mod.rs"),
                // a/b/c/d
                PathBuf::from("a.rs"),
                PathBuf::from("a/mod.rs"),
                PathBuf::from("a/b.rs"),
                PathBuf::from("a/b/mod.rs"),
                PathBuf::from("a/b/c.rs"),
                PathBuf::from("a/b/c/mod.rs"),
                PathBuf::from("a/b/c/d.rs"),
                PathBuf::from("a/b/c/d/mod.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_path() {
        let source = r#"
            #[path = "custom/path.rs"]
            mod foo;

            #[path = "../sibling/mod.rs"]
            mod sibling;

            #[path = "implementations"]
            mod impls {
                mod bar;
            }
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // foo
                PathBuf::from("custom/path.rs"),
                // sibling
                PathBuf::from("../sibling/mod.rs"),
                // impls
                PathBuf::from("impls.rs"),
                PathBuf::from("impls/mod.rs"),
                PathBuf::from("implementations/bar.rs"),
                PathBuf::from("implementations/bar/mod.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_parent_dir() {
        let source = r#"
            #[path = "../tests/unit/smoke.rs"]
            mod tests;

            include!("./generated/../generated.rs");
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("/crate/src/lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                PathBuf::from("/crate/tests/unit/smoke.rs"),
                PathBuf::from("/crate/src/generated.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_cfg() {
        let source = r#"
            #[cfg_attr(feature = "foo", path = "foo_impl.rs")]
            mod impl_module;

            #[cfg_attr(feature = "v1", path = "v1.rs")]
            #[cfg_attr(feature = "v2", path = "v2.rs")]
            mod versioned;

            #[cfg(feature = "serde")]
            mod serde_support;

            #[cfg(test)]
            mod tests {
                mod fixtures;
            }
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // impl_module
                PathBuf::from("foo_impl.rs"),
                PathBuf::from("impl_module.rs"),
                PathBuf::from("impl_module/mod.rs"),
                // versioned
                PathBuf::from("v1.rs"),
                PathBuf::from("v2.rs"),
                PathBuf::from("versioned.rs"),
                PathBuf::from("versioned/mod.rs"),
                // serde_support
                PathBuf::from("serde_support.rs"),
                PathBuf::from("serde_support/mod.rs"),
                // tests
                PathBuf::from("tests.rs"),
                PathBuf::from("tests/mod.rs"),
                PathBuf::from("tests/fixtures.rs"),
                PathBuf::from("tests/fixtures/mod.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_macros() {
        let source = r##"
            include!("generated/code.rs");
            include!(r#"path/to/file.rs"#);

            const SOURCE: &str = include_str!("./minicore.rs");
            const DATA: &[u8] = include_bytes!("data.rs");

            fake_macro!("some/path.rs", "other_arg");
            foo::bar::baz!("nested/call.rs");
        "##;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // include
                PathBuf::from("generated/code.rs"),
                PathBuf::from("path/to/file.rs"),
                // include_str
                PathBuf::from("./minicore.rs"),
                // include_bytes
                PathBuf::from("data.rs"),
                // fake_macro
                PathBuf::from("some/path.rs"),
                // foo::bar::baz
                PathBuf::from("nested/call.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_macro() {
        let source = r#"
            m! {
                mod foo;
                mod bar;
            }

            outer! {
                inner! {
                    mod nested;
                }
            }

            macro_rules! root {
                () => {
                    pub mod de;
                };
            }

            n! {
                #[path = "custom.rs"]
                mod explicit;
            }

            o! {
                mod inline {
                    mod child;
                }
            }
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // m
                PathBuf::from("foo.rs"),
                PathBuf::from("foo/mod.rs"),
                PathBuf::from("bar.rs"),
                PathBuf::from("bar/mod.rs"),
                // outer
                PathBuf::from("nested.rs"),
                PathBuf::from("nested/mod.rs"),
                // macro_rules
                PathBuf::from("de.rs"),
                PathBuf::from("de/mod.rs"),
                // n - #[path] attribute provides explicit path, no default paths
                PathBuf::from("custom.rs"),
                // o - inline module with nested child
                PathBuf::from("inline.rs"),
                PathBuf::from("inline/mod.rs"),
                PathBuf::from("inline/child.rs"),
                PathBuf::from("inline/child/mod.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_expanded() {
        let source = r#"
            mod normalize {
                #[path = "tests.rs"]
                mod tests {
                    #[path = "and-n-others.rs"]
                    mod and_n_others {
                        fn test() {}
                    }

                    #[path = "basic.rs"]
                    mod basic {
                        fn test() {}
                    }
                }
            }
        "#;

        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                // normalize
                PathBuf::from("normalize.rs"),
                PathBuf::from("normalize/mod.rs"),
                // normalize/tests
                PathBuf::from("normalize/tests.rs"),
                PathBuf::from("normalize/tests/mod.rs"),
                // and_n_others
                PathBuf::from("normalize/tests/and_n_others.rs"),
                PathBuf::from("normalize/tests/and_n_others/mod.rs"),
                PathBuf::from("normalize/tests/and-n-others.rs"),
                // basic
                PathBuf::from("normalize/tests/basic.rs"),
                PathBuf::from("normalize/tests/basic/mod.rs"),
            ])
        );
    }

    #[test]
    fn collects_paths_nested_attr() {
        // Example from the `tokio` repo.
        let parsed = ParsedSource::from_path_test(
            r#"
            #[cfg(windows)]
            #[path = "windows/sys.rs"]
            mod imp;

            #[cfg(not(windows))]
            #[path = "windows/stub.rs"]
            mod imp;
            "#,
            Path::new("signal/windows.rs"),
            false,
        );
        assert_eq!(
            parsed.paths,
            FxHashSet::from_iter([
                PathBuf::from("signal/windows/sys.rs"),
                PathBuf::from("signal/windows/stub.rs"),
            ])
        );
    }

    #[test]
    fn detects_normal_test() {
        let source = r"
            #[test]
            fn my_test() {}
        ";
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.has_tests);
    }

    #[test]
    fn detects_cfg_test_module() {
        let source = r"
            #[cfg(test)]
            mod tests {
                fn my_test() {}
            }
        ";
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.has_tests);
    }

    #[test]
    fn detects_test_behind_non_test_cfg() {
        let source = r"
            #[test]
            #[cfg(any(coverage, coverage_nightly))]
            fn my_test() {}
        ";
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.has_tests);
    }

    #[test]
    fn detects_test_behind_feature_cfg() {
        let source = r#"
            #[test]
            #[cfg(feature = "memory")]
            fn my_test() {}
        "#;
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.has_tests);
    }

    #[test]
    fn collects_imports_inside_cfg_attr() {
        // Regression test for https://github.com/Boshen/cargo-shear/issues/497
        let source = r#"
            #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
            pub struct Repro;
        "#;
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.imports.contains("serde"));
    }

    #[test]
    fn collects_imports_inside_nested_cfg_attr() {
        let source = r#"
            #[cfg_attr(feature = "a", cfg_attr(feature = "b", derive(serde::Serialize)))]
            pub struct Repro;
        "#;
        let parsed = ParsedSource::from_str(source, Path::new("lib.rs"));
        assert!(parsed.imports.contains("serde"));
    }
}
