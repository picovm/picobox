//! A Dockerfile as `pbox build` reads it: its instructions, each a logical
//! line (continuations joined, comments dropped, a RUN's heredocs taken
//! in), and the words of one, quotes removed and variables substituted, as
//! the Dockerfile reference says.

use std::collections::HashMap;

/// An instruction: its line's number, its keyword (upper case), and the
/// rest of it.
#[derive(Debug, PartialEq)]
pub struct Instruction {
    pub line: usize,
    pub keyword: String,
    pub args: String,
}

/// The instructions of `text`. A RUN's heredocs (`<<EOF`, `<<-EOF`,
/// `<<'EOF'`) are taken into its command, which is then a shell script:
/// its own line and then the heredocs' lines, which the shell reads; or,
/// when the command is a heredoc alone, its lines (BuildKit's two forms).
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
        let keyword = keyword.to_ascii_uppercase();
        let mut args = args.trim().to_owned();
        let ends = heredocs(&args);
        if !ends.is_empty() && keyword != "RUN" {
            return Err(format!("line {}: {keyword} <<: a heredoc is RUN's only", i + 1));
        }
        let alone = ends.len() == 1 && !args.contains(char::is_whitespace);
        let mut script = String::new();
        for (end, tabs) in &ends {
            let mut ended = false;
            for (_, l) in lines.by_ref() {
                let bare = if *tabs { l.trim_start_matches('\t') } else { l };
                ended = bare == end;
                // The shell strips `<<-`'s tabs itself; a script's are ours to.
                if !alone {
                    script.extend([l, "\n"]);
                } else if !ended {
                    script.extend([bare, "\n"]);
                }
                if ended {
                    break;
                }
            }
            if !ended {
                return Err(format!("line {}: heredoc {end} never ends", i + 1));
            }
        }
        if alone {
            args = script;
        } else if !ends.is_empty() {
            args = format!("{args}\n{script}");
        }
        all.push(Instruction { line: i + 1, keyword, args });
    }
    Ok(all)
}

/// The heredocs a command opens, in order: each one's terminating word, and
/// whether its lines' leading tabs go (`<<-`). A here-string (`<<<`) is
/// none.
fn heredocs(command: &str) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    let mut rest = command;
    while let Some(at) = rest.find("<<") {
        rest = &rest[at + 2..];
        if rest.starts_with('<') {
            rest = rest.trim_start_matches('<');
            continue;
        }
        let tabs = rest.starts_with('-');
        let marker = rest.trim_start_matches('-');
        let quote = marker.starts_with(['\'', '"']);
        let word = if quote { &marker[1..] } else { marker };
        let len = word.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(word.len());
        if len > 0 {
            found.push((word[..len].to_owned(), tabs));
        }
    }
    found
}

/// A command as an instruction gives it: the exec form, a JSON array, as
/// it is; the shell form run by `/bin/sh -c`, unsubstituted (the shell
/// substitutes).
pub fn command(args: &str) -> Vec<String> {
    match json_array(args) {
        Some(argv) => argv,
        None => vec!["/bin/sh".into(), "-c".into(), args.into()],
    }
}

/// `args` as a JSON array of strings, if it is one.
pub fn json_array(args: &str) -> Option<Vec<String>> {
    if !args.starts_with('[') {
        return None;
    }
    serde_json::from_str(args).ok()
}

/// The words of `args`, split at whitespace outside quotes: `'...'` taken
/// as it is, `"..."` with `$` substituted and `\` escaping `"`, `$` and
/// `\`; outside quotes `\` escaping any character and `$` substituted.
/// `$NAME`, `${NAME}`, `${NAME:-word}` (word if NAME is unset or empty)
/// and `${NAME:+word}` (word if it is set and not empty), from `vars`; an
/// unset name is empty.
pub fn words(args: &str, vars: &HashMap<String, String>) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    // A word begun: `""` is one, empty.
    let mut begun = false;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if begun {
                    words.push(std::mem::take(&mut word));
                    begun = false;
                }
                continue;
            }
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => word.push(c),
                    None => return Err(format!("{args}: a quote never ends")),
                }
            },
            '"' => loop {
                match chars.next() {
                    Some('"') => break,
                    Some('\\') if matches!(chars.peek(), Some('"' | '$' | '\\')) => {
                        word.push(chars.next().unwrap())
                    }
                    Some('$') => word.push_str(&variable(&mut chars, vars)?),
                    Some(c) => word.push(c),
                    None => return Err(format!("{args}: a quote never ends")),
                }
            },
            '\\' => word.extend(chars.next()),
            '$' => {
                // An empty value outside quotes begins no word, as in the shell.
                let value = variable(&mut chars, vars)?;
                begun |= !value.is_empty();
                word.push_str(&value);
                continue;
            }
            c => word.push(c),
        }
        begun = true;
    }
    if begun {
        words.push(word);
    }
    Ok(words)
}

/// The value of the variable after a `$` (`words`'), `$` itself if no name
/// follows.
fn variable(
    chars: &mut std::iter::Peekable<std::str::Chars>,
    vars: &HashMap<String, String>,
) -> Result<String, String> {
    let is_name = |c: &char| c.is_ascii_alphanumeric() || *c == '_';
    let value = |name: &str| vars.get(name).cloned().unwrap_or_default();
    if chars.next_if_eq(&'{').is_none() {
        let name: String = std::iter::from_fn(|| chars.next_if(is_name)).collect();
        return Ok(if name.is_empty() { "$".into() } else { value(&name) });
    }
    let mut inside = String::new();
    loop {
        match chars.next() {
            Some('}') => break,
            Some(c) => inside.push(c),
            None => return Err(format!("${{{inside}: a brace never ends")),
        }
    }
    // `NAME`, or `NAME:-word` or `NAME:+word`: any other form has no name.
    let default = inside.split_once(":-").map(|(name, word)| (name, Some(('-', word))));
    let alternate = || inside.split_once(":+").map(|(name, word)| (name, Some(('+', word))));
    let (name, word) = default.or_else(alternate).unwrap_or((&inside, None));
    if name.is_empty() || !name.chars().all(|c| is_name(&c)) {
        return Err(format!("${{{inside}}}: only :- and :+ are supported"));
    }
    let set = !value(name).is_empty();
    match word {
        None => Ok(value(name)),
        Some(('-', word)) => Ok(if set { value(name) } else { substituted(word, vars)? }),
        Some((_, word)) => Ok(if set { substituted(word, vars)? } else { String::new() }),
    }
}

/// `word` with its variables substituted (a `${NAME:-word}`'s word).
fn substituted(word: &str, vars: &HashMap<String, String>) -> Result<String, String> {
    let mut chars = word.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '$' => out.push_str(&variable(&mut chars, vars)?),
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn parsed(text: &str) -> Vec<(String, String)> {
        instructions(text).unwrap().into_iter().map(|i| (i.keyword, i.args)).collect()
    }

    fn pair(keyword: &str, args: &str) -> (String, String) {
        (keyword.into(), args.into())
    }

    /// Comments and empty lines go; a `\` joins lines, comments between
    /// them dropped; keywords in any case.
    #[test]
    fn lines_comments_and_continuations() {
        let text = "# syntax=docker/dockerfile:1\nFROM busybox\n\nrun echo a \\\n  # inside\n    b\\\n\n  c\nENV A=1\n";
        let all = instructions(text).unwrap();
        assert_eq!(all[0], Instruction { line: 2, keyword: "FROM".into(), args: "busybox".into() });
        assert_eq!(all[1].keyword, "RUN");
        assert_eq!(all[1].args, "echo a     b  c");
        assert_eq!(all[2].line, 9);
    }

    /// A heredoc after a command goes to the shell with it; one alone is
    /// the script; `<<-` strips a script's tabs; quotes on the word.
    #[test]
    fn heredocs_in_run() {
        let text = "RUN cat > /f <<'EOF'\na $HOME\nEOF\nRUN <<-EOS\n\techo hi\n\tEOS\nRUN python3 - <<\"PY\" && true\nprint(1)\nPY\n";
        assert_eq!(
            parsed(text),
            [
                pair("RUN", "cat > /f <<'EOF'\na $HOME\nEOF\n"),
                pair("RUN", "echo hi\n"),
                pair("RUN", "python3 - <<\"PY\" && true\nprint(1)\nPY\n"),
            ]
        );
        assert_eq!(parsed("RUN cat <<<word\n"), [pair("RUN", "cat <<<word")]);
        assert!(instructions("RUN cat <<EOF\nnever\n").is_err());
        assert!(instructions("COPY <<EOF /f\nx\nEOF\n").is_err());
    }

    #[test]
    fn exec_and_shell_forms() {
        assert_eq!(command(r#"["a", "b c"]"#), ["a", "b c"]);
        assert_eq!(command("echo $A"), ["/bin/sh", "-c", "echo $A"]);
        assert_eq!(command("[ -f x ] && y"), ["/bin/sh", "-c", "[ -f x ] && y"]);
    }

    /// Quotes, escapes, and each form of substitution.
    #[test]
    fn words_quotes_and_variables() {
        let v = vars(&[("A", "x y"), ("PATH", "/bin"), ("E", "")]);
        let w = |s| words(s, &v).unwrap();
        assert_eq!(w(r#"K="v w" L='$A' M=$A"#), ["K=v w", "L=$A", "M=x y"]);
        assert_eq!(w(r#"PATH="/opt/bin:${PATH}""#), ["PATH=/opt/bin:/bin"]);
        assert_eq!(w(r#"a\ b "\$A\"\x" $ ''"#), ["a b", "$A\"\\x", "$", ""]);
        assert_eq!(w("${E:-$PATH/d} ${A:+set} ${E:+no}${NONE}"), ["/bin/d", "set"]);
        assert!(words("'open", &v).is_err());
        assert!(words("${A", &v).is_err());
        assert!(words("${A/x/y}", &v).is_err());
    }
}
