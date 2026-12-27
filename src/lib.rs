//! CMake parser plugin — full-parse mode on tree-sitter-cmake (issue #48). Review
//! identity: commands are labeled `identifier(first-arg)` — `add_executable(app …)`
//! keeps the target name in the identity so editing its sources pairs under the
//! target; function/macro definitions are labeled by their defined name.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    tree::SemanticNodeBuilder,
    ts_convert::{convert_semantic, node_to_cst},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const LANGUAGE_ID: &str = "cmake";
const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

const DEFAULT_OLD: &str =
    "project(demo)\n\nadd_executable(app main.c)\n\ntarget_link_libraries(app m)\n";
const DEFAULT_NEW: &str =
    "project(demo)\n\nadd_executable(app main.c utils.c)\n\ntarget_link_libraries(app m)\n";

// Commands, definitions and arguments carry review meaning; parens, keywords and
// comments are dropped (not listed, no semantic children).
const SEMANTIC_TYPES: &[&str] = &[
    "source_file",
    "normal_command",
    "function_def",
    "macro_def",
    "block_def",
    "if_condition",
    "foreach_loop",
    "while_loop",
    "argument_list",
    "argument",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(path)
}

fn detect_language_impl(filename: &str, _content: &str) -> String {
    let name = basename(filename).to_lowercase();
    if name == "cmakelists.txt" || name.ends_with(".cmake") {
        LANGUAGE_ID.to_string()
    } else {
        String::new()
    }
}

/// First non-empty LEAF text under `node` (CstNode only carries text on leaves).
fn leaf_text(node: &CstNode) -> Option<String> {
    if node.is_leaf() {
        let text = node.text_or_empty().trim();
        if !text.is_empty() {
            return Some(text.chars().take(120).collect());
        }
        return None;
    }
    node.children.iter().find_map(leaf_text)
}

/// A command's review identity: `identifier(first-arg)` when a first argument exists —
/// the target/variable name is part of what the command IS about.
fn command_identity(node: &CstNode) -> Option<String> {
    let mut identifier = None;
    let mut first_arg = None;
    for child in &node.children {
        if child.node_type == "identifier" && identifier.is_none() {
            identifier = leaf_text(child);
        }
        if child.node_type == "argument_list" && first_arg.is_none() {
            first_arg = child
                .children
                .iter()
                .find(|c| c.node_type == "argument")
                .and_then(leaf_text);
        }
    }
    let identifier = identifier?;
    Some(match first_arg {
        Some(arg) => format!("{identifier}({arg})"),
        None => identifier,
    })
}

/// A definition's name: the first argument of its opening command.
fn definition_name(node: &CstNode, opener: &str) -> Option<String> {
    for child in &node.children {
        if child.node_type == opener {
            for grandchild in &child.children {
                if grandchild.node_type == "argument_list" {
                    return grandchild
                        .children
                        .iter()
                        .find(|c| c.node_type == "argument")
                        .and_then(leaf_text);
                }
            }
        }
    }
    None
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().trim().chars().take(120).collect();
    }
    match node.node_type.as_str() {
        "normal_command" => command_identity(node).unwrap_or_else(|| node.node_type.clone()),
        "function_def" => {
            definition_name(node, "function_command").unwrap_or_else(|| node.node_type.clone())
        }
        "macro_def" => {
            definition_name(node, "macro_command").unwrap_or_else(|| node.node_type.clone())
        }
        "block_def" => {
            definition_name(node, "block_command").unwrap_or_else(|| node.node_type.clone())
        }
        "argument" => leaf_text(node).unwrap_or_else(|| node.node_type.clone()),
        _ => node.node_type.clone(),
    }
}

/// A token tree-sitter had to insert to finish the parse (an unterminated `message(` recovers
/// with a MISSING `)`), as (label, start_line, start_col, end_line, end_col). Only MISSING
/// tokens count: tree-sitter-cmake also raises ERROR on some valid CMake (bracket comments,
/// parentheses in `$ENV{}`), so ERROR recovery stays silent as before.
///
/// A MISSING `}` that closes a variable reference is not counted either. CMake's file lexer
/// has no variable references: `$ENV{e(x)}` is argument text whose parentheses nest, and an
/// unclosed reference fails only when the argument is evaluated at configure time (RunCMake
/// ParenInENV).
type SyntaxError = (String, u32, u32, u32, u32);

const VARIABLE_REFERENCES: &[&str] = &["normal_var", "env_var", "cache_var"];

fn first_syntax_error(node: tree_sitter::Node<'_>) -> Option<SyntaxError> {
    let closes_reference = node
        .parent()
        .is_some_and(|parent| VARIABLE_REFERENCES.contains(&parent.kind()));
    if node.is_missing() && !closes_reference {
        let (start, end) = (node.start_position(), node.end_position());
        return Some((
            format!("missing {}", node.kind()),
            start.row as u32,
            start.column as u32,
            end.row as u32,
            end.column as u32,
        ));
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children.into_iter().find_map(first_syntax_error)
}

/// A command whose `(` is not on the line of its name (`message\n("a")`). The grammar takes any
/// white space there, but CMake stops with a parse error (RunCMake CommandError0).
fn first_detached_parenthesis(node: tree_sitter::Node<'_>) -> Option<SyntaxError> {
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    if node.kind().ends_with("_command") {
        let open = children.iter().find(|child| child.kind() == "(")?;
        let (name, start) = (node.start_position(), open.start_position());
        return (name.row != start.row).then(|| {
            (
                "expected ( after the command name".to_string(),
                name.row as u32,
                name.column as u32,
                start.row as u32,
                start.column as u32 + 1,
            )
        });
    }
    children.into_iter().find_map(first_detached_parenthesis)
}

/// A bracket comment with no closing bracket of its own length after it (`#[=[ a ]]`), which
/// CMake reads to the end of the file (RunCMake UnterminatedBracketComment). The source decides:
/// the grammar also finds no end for some comments that have one (`#[=[ a ]==]=]`).
fn first_open_comment(node: tree_sitter::Node<'_>, source: &str) -> Option<SyntaxError> {
    if matches!(node.kind(), "bracket_comment" | "bracket_comment_open") {
        let text = source.get(node.start_byte()..)?.strip_prefix("#[")?;
        let equals = text.len() - text.trim_start_matches('=').len();
        let close = format!("]{}]", "=".repeat(equals));
        let (start, end) = (node.start_position(), node.end_position());
        return (!text.contains(&close)).then(|| {
            (
                "unterminated bracket comment".to_string(),
                start.row as u32,
                start.column as u32,
                end.row as u32,
                end.column as u32,
            )
        });
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children
        .into_iter()
        .find_map(|child| first_open_comment(child, source))
}

/// A NUL, at which CMake stops reading (RunCMake NullTerminatedArgument).
fn first_nul(source: &str) -> Option<SyntaxError> {
    let before = &source[..source.find('\0')?];
    let row = before.matches('\n').count() as u32;
    let col = (before.len() - before.rfind('\n').map_or(0, |i| i + 1)) as u32;
    Some(("NUL character".to_string(), row, col, row, col + 1))
}

/// Byte offset of each line start, so a CST position (0-based row, byte column) maps back to
/// the source.
fn line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(source.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

fn byte_offset(starts: &[usize], line: u32, col: u32) -> Option<usize> {
    starts.get(line as usize).map(|start| start + col as usize)
}

/// An argument is its exact source text: quotes, brackets, inner whitespace and escape
/// sequences included. tree-sitter-cmake keeps the literal text of quoted and unquoted
/// arguments in HIDDEN tokens (`_quoted_text`, `_unquoted_text`), which the named-only CST
/// drops, so `"a \${v} 4"` kept only its `\$` escape and `" "` kept a blank leaf: the
/// value CMake sees was missing from the label and the hash (cmake-parser#5). Each
/// `argument` therefore becomes a leaf carrying its whole span. Its children (quoted/
/// bracket/unquoted forms, variable refs, escapes) are never semantic, so the emitted tree
/// keeps its shape.
fn keep_exact_argument_text(node: &mut CstNode, source: &str, starts: &[usize]) {
    if node.node_type == "argument" {
        let span = byte_offset(starts, node.start_line, node.start_col)
            .zip(byte_offset(starts, node.end_line, node.end_col))
            .and_then(|(start, end)| source.get(start..end));
        if let Some(text) = span {
            node.text = Some(text.chars().take(4096).collect());
            node.children.clear();
            return;
        }
    }
    for child in &mut node.children {
        keep_exact_argument_text(child, source, starts);
    }
}

fn parse_source(source: &str) -> Result<(CstNode, Option<SyntaxError>), String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_cmake::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load cmake grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "tree-sitter failed to parse CMake".to_string())?;
    let mut cst = node_to_cst(tree.root_node(), source.as_bytes());
    keep_exact_argument_text(&mut cst, source, &line_starts(source));
    let error = first_syntax_error(tree.root_node())
        .or_else(|| first_detached_parenthesis(tree.root_node()))
        .or_else(|| first_open_comment(tree.root_node(), source))
        .or_else(|| first_nul(source));
    Ok((cst, error))
}

fn contains_error(node: &intentumdiff_plugin_sdk::tree::SemanticNode) -> bool {
    node.node_type == "ERROR" || node.children.iter().any(contains_error)
}

fn process_impl(source: &str) -> String {
    let (cst, syntax_error) = match parse_source(source) {
        Ok(parsed) => parsed,
        Err(err) => return format!(r#"{{"error":"{}"}}"#, err),
    };
    let mut memo = std::collections::HashMap::new();
    let mut node =
        convert_semantic(&cst, "0", &mut memo, &is_semantic, &label_for).unwrap_or_else(|| {
            SemanticNodeBuilder::new("0", "source_file", LANGUAGE_ID, 0, 0, 0, 0, "0").build()
        });
    // An input tree-sitter could only finish by inserting a MISSING token (an unterminated
    // `message(`) must reach the host as a parse error, not as a clean tree: report it as an
    // ERROR node.
    if let Some((label, start_line, start_col, end_line, end_col)) = syntax_error {
        if !contains_error(&node) {
            let id = format!("{}.{}", node.id, node.children.len());
            node.children.push(
                SemanticNodeBuilder::new(
                    id, "ERROR", label, start_line, start_col, end_line, end_col, "",
                )
                .build(),
            );
        }
    }
    match serde_json::to_string(&node) {
        Ok(serialized) => serialized,
        Err(err) => format!(r#"{{"error":"Serialisation error: {}"}}"#, err),
    }
}

struct CmakeParser;

impl Guest for CmakeParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }

    fn grammar_id() -> String {
        LANGUAGE_ID.to_string()
    }

    fn detect_language(filename: String, content: String) -> String {
        detect_language_impl(&filename, &content)
    }

    fn preprocess_source(source: String) -> String {
        source
    }

    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: DEFAULT_OLD.to_string(),
            new: DEFAULT_NEW.to_string(),
        }
    }

    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }

    fn trivia_node_types() -> Vec<String> {
        vec![]
    }

    fn language_ids() -> Vec<String> {
        vec![LANGUAGE_ID.to_string()]
    }

    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }

    fn priority() -> i32 {
        5
    }
}

export!(CmakeParser);

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        CmakeParser::process(source.to_string(), "cmake".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        CmakeParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("CMakeLists.txt", "", "cmake"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "cmake",
        language_ids: ["cmake"],
        samples: [
            &CmakeParser::example("cmake".to_string()).old,
            &CmakeParser::example("cmake".to_string()).new,
        ],
        exported_grammar_id: CmakeParser::grammar_id,
        exported_language_ids: CmakeParser::language_ids,
    }
    use intentumdiff_plugin_sdk::tree::SemanticNode;

    fn labels_by_type(node: &SemanticNode, node_type: &str, out: &mut Vec<String>) {
        if node.node_type == node_type {
            out.push(node.label.clone());
        }
        for child in &node.children {
            labels_by_type(child, node_type, out);
        }
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert_eq!(CmakeParser::get_parser_mode(), ParserMode::FullParse);
    }

    #[test]
    fn detects_cmake_files() {
        assert_eq!(detect_language_impl("CMakeLists.txt", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("cmake/deps.cmake", ""), LANGUAGE_ID);
        assert_eq!(detect_language_impl("main.rs", ""), "");
    }

    #[test]
    fn commands_carry_identifier_and_target_identity() {
        let parsed = process_impl(DEFAULT_NEW);
        intentumdiff_plugin_sdk::testing::assert_valid_json(&parsed, LANGUAGE_ID);
        let root: SemanticNode = serde_json::from_str(&parsed).unwrap();
        let mut commands = Vec::new();
        labels_by_type(&root, "normal_command", &mut commands);
        assert_eq!(
            commands,
            vec![
                "project(demo)".to_string(),
                "add_executable(app)".to_string(),
                "target_link_libraries(app)".to_string(),
            ],
            "commands: {commands:?}"
        );
    }

    #[test]
    fn the_same_source_parses_the_same_way_every_time() {
        // cmake-parser#4: the vendored scanner's state started uninitialised, so the FIRST
        // parse in a process dropped `message(${var with space})` (an empty tree) and later
        // parses did not: a file diffed against itself reported an ADDITION. Every call,
        // first included, must give the same tree, and the command must be in it.
        for source in [
            "message(${var with space})\n",
            "message(${a ${b}})\nset(x [[bracket]])\n",
            DEFAULT_OLD,
        ] {
            let first = process_impl(source);
            for _ in 0..3 {
                assert_eq!(process_impl(source), first, "{source:?}");
            }
            let root: SemanticNode = serde_json::from_str(&first).unwrap();
            let mut commands = Vec::new();
            labels_by_type(&root, "normal_command", &mut commands);
            assert!(
                !commands.is_empty(),
                "{source:?}: commands dropped: {first}"
            );
        }
    }

    /// The vendored scanner's state (`struct TreeSitterCMakeState`): `unsigned level; enum token`.
    #[repr(C)]
    struct ScannerState {
        level: u32,
        token: u32,
    }

    extern "C" {
        fn tree_sitter_cmake_external_scanner_create() -> *mut ScannerState;
        fn tree_sitter_cmake_external_scanner_destroy(payload: *mut ScannerState);
        fn tree_sitter_cmake_external_scanner_deserialize(
            payload: *mut ScannerState,
            buffer: *const u8,
            length: u32,
        );
    }

    #[test]
    fn scanner_state_starts_and_restarts_neutral() {
        // cmake-parser#4, deterministically: `token == 0` is BRACKET_ARGUMENT_OPEN, which made
        // the first parse swallow ordinary input. A new state and a state reset by a parse
        // start (deserialize with no saved state) must both hold the neutral LINE_COMMENT (6).
        const LINE_COMMENT: u32 = 6;
        unsafe {
            let state = tree_sitter_cmake_external_scanner_create();
            assert!(!state.is_null());
            assert_eq!(
                ((*state).level, (*state).token),
                (0, LINE_COMMENT),
                "create"
            );
            (*state).level = 3;
            (*state).token = 0;
            tree_sitter_cmake_external_scanner_deserialize(state, std::ptr::null(), 0);
            assert_eq!(((*state).level, (*state).token), (0, LINE_COMMENT), "reset");
            tree_sitter_cmake_external_scanner_destroy(state);
        }
    }

    #[test]
    fn invalid_input_reaches_the_host_as_a_parse_error() {
        // With the scanner fixed, an unterminated call recovers with only a MISSING `)`;
        // the tree must still carry an ERROR node (RunCMake UnterminatedCall1/2), and valid
        // input must carry none.
        for invalid in [
            "message(\n\n\nmessage(\"Additional message\")\n",
            "set(var \"\\\n\")\nmessage(\n\n\n",
            "message\n  (\"Example Message\")\n",
            "if(A)\n  message\n(a)\nendif()\n",
            "if\n(A)\nendif()\n",
            "#[=[\n#]]\n",
            "#[[ a\nmessage(b)\n",
            "set(A\n b\0c)\n",
        ] {
            let root: SemanticNode = serde_json::from_str(&process_impl(invalid)).unwrap();
            let mut errors = Vec::new();
            labels_by_type(&root, "ERROR", &mut errors);
            assert!(!errors.is_empty(), "{invalid:?}: no ERROR node: {root:?}");
        }
        for valid in [
            DEFAULT_OLD,
            DEFAULT_NEW,
            "message(${var})\n",
            "message (\n  a\n  (b)\n)\n",
            "if (A\n  AND (B))\nendif ()\n",
            "#[=[ a ]] ]=]\nmessage(a) #[[ b ]]\n",
            "#[a] b\n#[== c\nmessage(a)\n",
            "#[=[\n#]]\nmessage(a)\n#]==]=]\nmessage(b)\n",
        ] {
            let root: SemanticNode = serde_json::from_str(&process_impl(valid)).unwrap();
            let mut errors = Vec::new();
            labels_by_type(&root, "ERROR", &mut errors);
            assert!(errors.is_empty(), "{valid:?}: {errors:?}");
        }
    }

    #[test]
    fn an_unclosed_variable_reference_is_not_a_file_syntax_error() {
        // RunCMake ParenInENV: CMake's file lexer has no variable references, so
        // `$ENV{e(x)}` is argument text whose parentheses nest; only evaluating it at
        // configure time fails. tree-sitter-cmake closes the reference with a MISSING `}`,
        // which must not turn the valid file into a parse error. An unterminated call
        // still is one.
        for valid in [
            "set(\"ENV{e(x)}\" value)\nmessage(-->$ENV{e(x)}<--)\n",
            "message(${a(b)})\n",
            "message($CACHE{a(b)})\n",
        ] {
            let root: SemanticNode = serde_json::from_str(&process_impl(valid)).unwrap();
            let mut errors = Vec::new();
            labels_by_type(&root, "ERROR", &mut errors);
            assert!(errors.is_empty(), "{valid:?}: {errors:?}");
        }
        let root: SemanticNode =
            serde_json::from_str(&process_impl("message(-->$ENV{e(x)}<--\n")).unwrap();
        let mut errors = Vec::new();
        labels_by_type(&root, "ERROR", &mut errors);
        assert_eq!(errors, vec!["missing )".to_string()]);
    }

    #[test]
    fn a_mismatched_close_inside_a_bracket_does_not_hide_the_real_close() {
        // RunCMake BracketComment3: `#]=]]` closes a level-0 `#[[` bracket comment; the
        // command after it must be parsed, and the file is valid (no ERROR node).
        let source = "#[[Text on opening line\nmessage(FATAL_ERROR \"x\")\n#]=]]\nmessage(STATUS \"after\")\n";
        let root: SemanticNode = serde_json::from_str(&process_impl(source)).unwrap();
        let mut commands = Vec::new();
        labels_by_type(&root, "normal_command", &mut commands);
        assert_eq!(commands, vec!["message(STATUS)".to_string()], "{root:?}");
        let mut errors = Vec::new();
        labels_by_type(&root, "ERROR", &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
    }

    fn arguments(source: &str) -> (Vec<String>, String) {
        let root: SemanticNode = serde_json::from_str(&process_impl(source)).unwrap();
        let mut labels = Vec::new();
        labels_by_type(&root, "argument", &mut labels);
        (labels, root.structural_hash)
    }

    #[test]
    fn quoted_arguments_keep_their_exact_content() {
        // cmake-parser#5: the text of a quoted argument lives in hidden grammar tokens, so
        // inner whitespace and the text around an escape sequence never reached the tree;
        // `" "` -> `"  "` and `"a \${v} 4"` -> `"a \${v} 5"` diffed as style-only.
        let cases = [
            (
                "message(a \" \" b)\n",
                "message(a \"  \" b)\n",
                "\" \"",
                "\"  \"",
            ),
            (
                "message(\"a \\${v} 4\")\n",
                "message(\"a \\${v} 5\")\n",
                "\"a \\${v} 4\"",
                "\"a \\${v} 5\"",
            ),
            ("set(x a\\;b)\n", "set(x c\\;b)\n", "a\\;b", "c\\;b"),
            (
                "set(x \"q${Y}r\")\n",
                "set(x \"q${Y}s\")\n",
                "\"q${Y}r\"",
                "\"q${Y}s\"",
            ),
            (
                "set(x [=[ z ]=])\n",
                "set(x [=[  z ]=])\n",
                "[=[ z ]=]",
                "[=[  z ]=]",
            ),
        ];
        for (old, new, old_arg, new_arg) in cases {
            let (old_labels, old_hash) = arguments(old);
            let (new_labels, new_hash) = arguments(new);
            assert!(
                old_labels.iter().any(|l| l == old_arg),
                "{old:?}: {old_labels:?}"
            );
            assert!(
                new_labels.iter().any(|l| l == new_arg),
                "{new:?}: {new_labels:?}"
            );
            assert_ne!(old_hash, new_hash, "{old:?} -> {new:?}");
        }
        // Whitespace BETWEEN arguments is still trivia.
        assert_eq!(
            arguments("message(a  \"x y\"   b)\n"),
            arguments("message(a \"x y\" b)\n")
        );
    }

    #[test]
    fn source_list_edit_changes_the_root_hash() {
        let old: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_OLD)).unwrap();
        let new: SemanticNode = serde_json::from_str(&process_impl(DEFAULT_NEW)).unwrap();
        assert_ne!(old.structural_hash, new.structural_hash);
    }
}
