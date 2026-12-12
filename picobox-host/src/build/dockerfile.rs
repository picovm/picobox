//! A Dockerfile as `pbox build` reads it: its instructions, each a logical
//! line (continuations joined, comments dropped, a RUN's heredocs taken
//! in), and an instruction's words, quotes removed and variables
//! substituted, as the Dockerfile reference says, in the forms agent
//! benchmarks' Dockerfiles use.

use std::collections::HashMap;

/// An instruction: its line's number, its keyword, and the rest of it.
#[derive(Debug, PartialEq)]
pub struct Instruction {
    pub line: usize,
    pub keyword: String,
    pub args: String,
}

/// The instructions of `text`. A RUN's heredocs (`cat > f <<'EOF'`) are
/// taken into its command: its line, then the heredocs' lines, which the
/// shell reads.
pub fn instructions(text: &str) -> Result<Vec<Instruction>, String> {
    let mut all = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((i, line)) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut logical = String::new();
        let mut part = line;
        // A line ending in `\` goes on; comments and empty lines inside
        // are dropped.
        while let Some(head) = part.trim_end().strip_suffix('\\') {
            logical.push_str(head);
            let next = lines.by_ref().map(|(_, l)| l).find(|l| {
                let l = l.trim();
                !l.is_empty() && !l.starts_with('#')
            });
            part = next.unwrap_or("");
        }
        logical.push_str(part);
        let logical = logical.trim();
        let (keyword, args) = logical.split_once(char::is_whitespace).unwrap_or((logical, ""));
        let mut args = args.trim().to_owned();
        let ends = heredocs(&args).map_err(|e| format!("line {}: {e}", i + 1))?;
        if !ends.is_empty() && keyword != "RUN" {
            return Err(format!("line {}: {keyword} <<: a heredoc is RUN's only", i + 1));
        }
        if !ends.is_empty() && args.starts_with("<<") {
            return Err(format!("line {}: RUN <<: a heredoc alone is not supported", i + 1));
        }
        for end in ends {
            loop {
                let Some((_, l)) = lines.next() else {
                    return Err(format!("line {}: heredoc {end} never ends", i + 1));
                };
                args.extend(["\n", l]);
                if l == end {
                    break;
                }
            }
        }
        all.push(Instruction { line: i + 1, keyword: keyword.to_owned(), args });
    }
    Ok(all)
}

/// The heredocs a command opens (`<<EOF`, `<<'EOF'`, `<<"EOF"`), in order:
/// each one's ending word. A here-string (`<<<`) is none, and so is a `<<`
/// in quotes (`python3 -c "print(1<<8)"`); `<<-`, which strips tabs, is
/// refused (no agent benchmark's Dockerfile uses it).
fn heredocs(command: &str) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(next) = command[from..].find("<<") {
        let at = from + next;
        let rest = command[at..].trim_start_matches('<');
        from = command.len() - rest.len();
        let here_string = from - at > 2;
        if here_string || is_in_quotes(&command[..at]) {
            continue;
        }
        if rest.starts_with('-') {
            return Err("<<- heredoc not supported".into());
        }
        let word = rest.trim_start_matches(['\'', '"']);
        let in_word = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let len = word.find(|c: char| !in_word(c)).unwrap_or(word.len());
        if len > 0 {
            found.push(word[..len].to_owned());
        }
    }
    Ok(found)
}

/// Whether the end of `text` is inside quotes (`'...'` or `"..."`), a
/// backslash escaping the next character outside single quotes, as the
/// shell reads them.
fn is_in_quotes(text: &str) -> bool {
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => _ = chars.next(),
            (None, '\'' | '"') => quote = Some(c),
            _ => {}
        }
    }
    quote.is_some()
}

/// A command as an instruction gives it: the exec form, a JSON array, as
/// it is; the shell form run by `/bin/sh -c`, unsubstituted (the shell
/// substitutes).
pub fn command(args: &str) -> Vec<String> {
    let exec = args.starts_with('[').then(|| serde_json::from_str(args).ok()).flatten();
    exec.unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into(), args.into()])
}

/// The words of `args`, split at whitespace outside quotes: `'...'` as it
/// is, `"..."` and a bare word with `$NAME` and `${NAME}` substituted from
/// `vars` (an unset name is empty), `\` escaping the next character.
pub fn words(args: &str, vars: &HashMap<String, String>) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    // Whether a word has begun: `""` is one, empty.
    let mut begun = false;
    let mut quote = None;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => {
                if begun {
                    words.push(std::mem::take(&mut word));
                }
                begun = false;
                continue;
            }
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.push(c),
            // In double quotes, `\` escapes only `"`, `$` and itself.
            (Some('"'), '\\') if !matches!(chars.peek(), Some('"' | '$' | '\\')) => word.push(c),
            (_, '\\') => word.extend(chars.next()),
            (_, '$') => word.push_str(&variable(&mut chars, vars)?),
            (_, c) => word.push(c),
        }
        begun = true;
    }
    if quote.is_some() {
        return Err(format!("{args}: a quote never ends"));
    }
    if begun {
        words.push(word);
    }
    Ok(words)
}

/// The value of the variable after a `$` (`words`'), or `$` itself if no
/// name follows.
fn variable(
    chars: &mut std::iter::Peekable<std::str::Chars>,
    vars: &HashMap<String, String>,
) -> Result<String, String> {
    let braced = chars.next_if_eq(&'{').is_some();
    let is_name = |c: &char| c.is_ascii_alphanumeric() || *c == '_';
    let name: String = std::iter::from_fn(|| chars.next_if(is_name)).collect();
    if braced && chars.next() != Some('}') {
        return Err(format!("${{{name}...: only ${{NAME}} is supported"));
    }
    if name.is_empty() && !braced {
        return Ok("$".into());
    }
    Ok(vars.get(&name).cloned().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Vec<(String, String)> {
        instructions(text).unwrap().into_iter().map(|i| (i.keyword, i.args)).collect()
    }

    fn pair(keyword: &str, args: &str) -> (String, String) {
        (keyword.into(), args.into())
    }

    /// Comments and empty lines go; a `\` joins lines, comments between
    /// them dropped.
    #[test]
    fn lines_comments_and_continuations() {
        let text = "# syntax=docker/dockerfile:1\nFROM busybox\n\nRUN echo a \\\n  # inside\n    b\\\n\n  c\nENV A=1\n";
        let all = instructions(text).unwrap();
        assert_eq!(all[0], Instruction { line: 2, keyword: "FROM".into(), args: "busybox".into() });
        assert_eq!(all[1].args, "echo a     b  c");
        assert_eq!(all[2].line, 9);
    }

    /// A heredoc goes to the shell with its command, as many as it opens;
    /// a heredoc alone, or outside RUN, is refused.
    #[test]
    fn heredocs_in_run() {
        let text = "RUN cat > /f <<'EOF'\na $HOME\nEOF\nRUN python3 - <<\"PY\" && cat <<A-B\nprint(1)\nPY\nx\nA-B\nENV B=1\n";
        assert_eq!(
            parsed(text),
            [
                pair("RUN", "cat > /f <<'EOF'\na $HOME\nEOF"),
                pair("RUN", "python3 - <<\"PY\" && cat <<A-B\nprint(1)\nPY\nx\nA-B"),
                pair("ENV", "B=1"),
            ]
        );
        assert_eq!(parsed("RUN cat <<<word\n"), [pair("RUN", "cat <<<word")]);
        // A shift in quotes opens none.
        let shift = r#"python3 -c "print(1<<8)" && echo 'a<<b'"#;
        assert_eq!(parsed(&format!("RUN {shift}\n")), [pair("RUN", shift)]);
        let tabbed = instructions("RUN cat <<-END\n\tbody\n\tEND\n").unwrap_err();
        assert!(tabbed.starts_with("line 1: <<- heredoc not supported"), "{tabbed}");
        assert!(instructions("RUN cat <<EOF\nnever\n").unwrap_err().contains("never ends"));
        assert!(instructions("RUN <<EOF\necho\nEOF\n").unwrap_err().contains("alone"));
        assert!(instructions("COPY <<EOF /f\nx\nEOF\n").unwrap_err().contains("RUN's only"));
    }

    #[test]
    fn exec_and_shell_forms() {
        assert_eq!(command(r#"["a", "b c"]"#), ["a", "b c"]);
        assert_eq!(command("[]"), Vec::<String>::new());
        assert_eq!(command("echo $A"), ["/bin/sh", "-c", "echo $A"]);
        assert_eq!(command("[ -f x ] && y"), ["/bin/sh", "-c", "[ -f x ] && y"]);
    }

    /// Quotes, escapes, and both forms of substitution.
    #[test]
    fn words_quotes_and_variables() {
        let v = HashMap::from([("A".to_string(), "x y".to_string()), ("P".into(), "/bin".into())]);
        let w = |s| words(s, &v).unwrap();
        assert_eq!(w(r#"K="v w" L='$A' M=$A"#), ["K=v w", "L=$A", "M=x y"]);
        assert_eq!(w(r#"PATH="/opt/bin:${P}" Q=$P/x"#), ["PATH=/opt/bin:/bin", "Q=/bin/x"]);
        assert_eq!(w(r#"a\ b "\"" $ '' $NONE"#), ["a b", "\"", "$", "", ""]);
        assert_eq!(w(r#""x\y\$" z\y"#), ["x\\y$", "zy"]);
        assert!(words("'open", &v).is_err());
        assert!(words("${A:-x}", &v).is_err());
    }
}
