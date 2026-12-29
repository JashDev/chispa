//! Decides whether a Dart change goes in with a hot reload or needs a hot restart.
//!
//! A hot reload compiles and does not complain when a change cannot apply: the old code keeps
//! running. The known cases are a new `enum` value, a new `static` field, the initializer of a
//! top-level variable (already evaluated) and `main`. When in doubt, restart: it costs a second or
//! two and does not lie.
//!
//! Lines are compared after stripping comments and string contents, so a word inside a comment or
//! a string never triggers a restart.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Reload,
    Restart(String),
}

pub fn classify(path: &str, old: Option<&str>, new: &str) -> Step {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name == "main.dart" || name.starts_with("main_") {
        return Step::Restart(format!("{name}: main"));
    }
    let Some(old) = old else { return Step::Reload };
    let (old_info, new_info) = (Info::of(old), Info::of(new));
    let (added, removed) = diff(&old_info.code, &new_info.code);
    for (lines, info) in [(&added, &new_info), (&removed, &old_info)] {
        for &i in lines {
            if let Some(why) = reason(i, info) {
                return Step::Restart(format!("{name}: {why}"));
            }
        }
    }
    Step::Reload
}

fn reason(i: usize, info: &Info) -> Option<&'static str> {
    let code = info.code[i].trim();
    if code.is_empty() {
        return None;
    }
    let toks = tokens(code);
    if toks.contains(&"enum") {
        return Some("enum");
    }
    if info.in_enum[i] {
        return Some("enum value");
    }
    if toks.contains(&"static") && is_field(code, &toks) {
        return Some("static field");
    }
    // Top-level variable: its initializer already ran and a reload does not run it again.
    if info.depth[i] == 0
        && matches!(toks.first(), Some(&("final" | "var" | "late" | "const")))
        && code.contains('=')
    {
        return Some("top-level variable");
    }
    None
}

/// A field, not a method or accessor: no `(` before the first `=` (if any).
fn is_field(code: &str, toks: &[&str]) -> bool {
    if toks.contains(&"get") || toks.contains(&"set") || toks.contains(&"operator") {
        return false;
    }
    match (code.find('('), code.find('=')) {
        (None, _) => true,
        (Some(p), Some(e)) => e < p,
        (Some(_), None) => false,
    }
}

fn tokens(code: &str) -> Vec<&str> {
    code.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Indices of added lines (in `new`) and removed lines (in `old`), as a multiset: enough to
/// classify, no ordered diff needed.
fn diff(old: &[String], new: &[String]) -> (Vec<usize>, Vec<usize>) {
    let mut count: HashMap<&str, i64> = HashMap::new();
    for l in old {
        *count.entry(l).or_default() += 1;
    }
    for l in new {
        *count.entry(l).or_default() -= 1;
    }
    let pick = |lines: &[String], sign: i64| -> Vec<usize> {
        let mut left = count.clone();
        lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| {
                let c = left.get_mut(l.as_str())?;
                (*c * sign > 0).then(|| {
                    *c -= sign;
                    i
                })
            })
            .collect()
    };
    (pick(new, -1), pick(old, 1))
}

/// Per line: code without comments or string contents, brace depth at its start, and whether it
/// sits inside an `enum` body.
struct Info {
    code: Vec<String>,
    depth: Vec<i32>,
    in_enum: Vec<bool>,
}

impl Info {
    fn of(text: &str) -> Self {
        let code = strip(text);
        let (mut depth, mut in_enum) = (Vec::new(), Vec::new());
        let mut d = 0i32;
        let mut enum_depth: Option<i32> = None;
        let mut pending_enum = false;
        for l in &code {
            if enum_depth.is_none() && tokens(l).contains(&"enum") {
                pending_enum = true;
            }
            depth.push(d);
            in_enum.push(enum_depth.is_some_and(|e| d > e));
            for c in l.chars() {
                match c {
                    '{' => {
                        if pending_enum {
                            enum_depth = Some(d);
                            pending_enum = false;
                        }
                        d += 1;
                    }
                    '}' => {
                        d -= 1;
                        if enum_depth == Some(d) {
                            enum_depth = None;
                        }
                    }
                    _ => {}
                }
            }
        }
        Info { code, depth, in_enum }
    }
}

/// Blanks comments and the contents of string literals, keeping one output line per input line.
/// Handles `//`, `/* */` (nested, multi-line), '…', "…", and triple-quoted strings.
fn strip(text: &str) -> Vec<String> {
    #[derive(PartialEq, Clone, Copy)]
    enum S {
        Code,
        Block(u32),
        Str(char, bool),
    }
    let mut state = S::Code;
    let mut out = Vec::new();
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        let mut o = String::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            match state {
                S::Code => {
                    if c == '/' && next == Some('/') {
                        break;
                    } else if c == '/' && next == Some('*') {
                        state = S::Block(1);
                        i += 1;
                    } else if c == '\'' || c == '"' {
                        let triple = chars.get(i + 1) == Some(&c) && chars.get(i + 2) == Some(&c);
                        state = S::Str(c, triple);
                        o.push(c);
                        i += if triple { 2 } else { 0 };
                    } else {
                        o.push(c);
                    }
                }
                S::Block(n) => {
                    if c == '*' && next == Some('/') {
                        state = if n == 1 { S::Code } else { S::Block(n - 1) };
                        i += 1;
                    } else if c == '/' && next == Some('*') {
                        state = S::Block(n + 1);
                        i += 1;
                    }
                }
                S::Str(q, triple) => {
                    if c == '\\' {
                        i += 1;
                    } else if c == q
                        && (!triple || (chars.get(i + 1) == Some(&q) && chars.get(i + 2) == Some(&q)))
                    {
                        o.push(q);
                        state = S::Code;
                        i += if triple { 2 } else { 0 };
                    }
                }
            }
            i += 1;
        }
        // A single-quoted string never spans lines; a triple-quoted one does.
        if let S::Str(_, false) = state {
            state = S::Code;
        }
        out.push(o);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restart(path: &str, old: &str, new: &str) -> bool {
        matches!(classify(path, Some(old), new), Step::Restart(_))
    }

    #[test]
    fn method_body_is_reload() {
        let old = "class A {\n  int f() {\n    return 1;\n  }\n}\n";
        let new = "class A {\n  int f() {\n    return 2;\n  }\n}\n";
        assert_eq!(classify("lib/a.dart", Some(old), new), Step::Reload);
    }

    #[test]
    fn new_enum_value_is_restart() {
        let old = "enum Color {\n  red,\n  blue,\n}\n";
        let new = "enum Color {\n  red,\n  blue,\n  green,\n}\n";
        assert!(restart("lib/c.dart", old, new));
    }

    #[test]
    fn enhanced_enum_value_with_args_is_restart() {
        let old = "enum E {\n  a(1),\n  b(2);\n  const E(this.n);\n  final int n;\n}\n";
        let new = "enum E {\n  a(1),\n  b(2),\n  c(3);\n  const E(this.n);\n  final int n;\n}\n";
        assert!(restart("lib/e.dart", old, new));
    }

    #[test]
    fn code_after_an_enum_is_not_inside_it() {
        let old = "enum E { a, b }\nint f() {\n  return 1;\n}\n";
        let new = "enum E { a, b }\nint f() {\n  return 2;\n}\n";
        assert_eq!(classify("lib/e.dart", Some(old), new), Step::Reload);
    }

    #[test]
    fn static_field_is_restart_static_method_is_not() {
        let old = "class A {\n  static int f() {\n    return 1;\n  }\n}\n";
        let field = "class A {\n  static final x = Foo();\n  static int f() {\n    return 1;\n  }\n}\n";
        let method = "class A {\n  static int f() {\n    return 3;\n  }\n}\n";
        let getter = "class A {\n  static int get g => 1;\n  static int f() {\n    return 1;\n  }\n}\n";
        assert!(restart("lib/a.dart", old, field));
        assert_eq!(classify("lib/a.dart", Some(old), method), Step::Reload);
        assert_eq!(classify("lib/a.dart", Some(old), getter), Step::Reload);
    }

    #[test]
    fn top_level_variable_and_main_are_restart() {
        assert!(restart("lib/g.dart", "final x = 1;\n", "final x = 2;\n"));
        assert!(restart("lib/main.dart", "a", "b"));
        assert!(restart("lib/main_dev.dart", "a", "b"));
    }

    #[test]
    fn words_in_comments_and_strings_do_not_count() {
        let old = "void f() {\n  print('a');\n}\n";
        let new =
            "void f() {\n  // static enum here\n  print('static enum');\n  /* enum\n  static x = 1; */\n}\n";
        assert_eq!(classify("lib/f.dart", Some(old), new), Step::Reload);
    }

    #[test]
    fn triple_quoted_string_spanning_lines() {
        let old = "void f() {\n  print(1);\n}\n";
        let new = "void f() {\n  print('''\n  enum static\n  ''');\n}\n";
        assert_eq!(classify("lib/f.dart", Some(old), new), Step::Reload);
    }

    #[test]
    fn new_file_is_reload() {
        assert_eq!(classify("lib/n.dart", None, "class N {}"), Step::Reload);
    }
}
