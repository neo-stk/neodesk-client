//! What a computer says about a paste, in the language of the person who
//! reads it.

/// The first line of the message Windows' file clipboard sends when it left
/// files out of a paste (wf_cliprdr.c), followed by their names. It travels
/// in English, so that an app without this module shows it too.
const PASTE_NAMES_REFUSED: &str = "Windows doesn't allow these names, so they were not pasted:";

/// The text of a message box, translated when it is about files a paste
/// left out.
pub fn localized(text: &str) -> String {
    match text.strip_prefix(PASTE_NAMES_REFUSED) {
        Some(names) => crate::lang::translate_with("nd-paste-names-refused", &[names.trim_start()]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_names_are_told_in_the_users_language() {
        assert!(
            include_str!("../libs/clipboard/src/windows/wf_cliprdr.c")
                .contains(&format!("msg.msg = \"{PASTE_NAMES_REFUSED}\";")),
            "the clipboard sends another text"
        );
        let names = "a:b.txt\nCON";
        assert_eq!(
            localized(&format!("{PASTE_NAMES_REFUSED} \n{names}")),
            crate::lang::translate_with("nd-paste-names-refused", &[names])
        );
        assert_eq!(localized("Something else: CON"), "Something else: CON");
    }
}
