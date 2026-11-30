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

#[cfg(test)]
mod tests {
    use super::*;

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
