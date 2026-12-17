//! POSIX shell quoting for text sent to a remote `sh`.

/// Quote one word so `sh` reads it back unchanged. A NUL byte can't be
/// passed to a shell at all, so it is dropped.
pub fn quote(s: &str) -> String {
    let s = s.replace('\0', "");
    shlex::try_quote(&s)
        .expect("no NUL left to refuse")
        .into_owned()
}

/// Quote and join words into one command line.
pub fn join<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|w| quote(w.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` as a POSIX extended regex that matches only itself (for `pgrep`).
pub fn ere_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ere_literals() {
        assert_eq!(ere_literal("/home/me/x"), "/home/me/x");
        assert_eq!(
            ere_literal("a.b*c$(d)[e]{f}|g+h?i^j\\k"),
            "a\\.b\\*c\\$\\(d\\)\\[e\\]\\{f\\}\\|g\\+h\\?i\\^j\\\\k"
        );
        // grep -E agrees: the escaped pattern matches the text, and only it.
        let text = "/m/a.b (1)+[x]";
        let pat = ere_literal(text);
        let run = |input: &str| {
            std::process::Command::new("grep")
                .args(["-qxE", "--", &pat])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut c| {
                    use std::io::Write;
                    c.stdin.take().unwrap().write_all(input.as_bytes())?;
                    c.wait()
                })
                .unwrap()
                .success()
        };
        assert!(run(text));
        assert!(!run("/m/aXb (1)+[x]"));
    }

    #[test]
    fn plain_words_stay_plain() {
        assert_eq!(quote("borg"), "borg");
        assert_eq!(quote("/home/me"), "/home/me");
        assert_eq!(join(&["borg", "create"]), "borg create");
    }

    #[test]
    fn sh_reads_every_word_back_unchanged() {
        let words = [
            "",
            "a b",
            "it's",
            "$HOME",
            "`id`",
            "\"q\"",
            "back\\slash",
            "new\nline",
            "*",
            "~",
            "--x=1",
            "a\0b",
        ];
        // printf ends each argument with a NUL (none can contain one).
        let script = format!("printf '%s\\0' {}", join(&words));
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let got: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(String::from)
            .collect();
        let want: Vec<String> = words.iter().map(|w| w.replace('\0', "")).collect();
        assert_eq!(got, want);
    }
}
