//! An account of this computer as the account database names it, and
//! whether it is a login screen's.
//!
//! The session of a login screen has logind's class `greeter` when its
//! display manager asks for it, as GDM, SDDM, LightDM and greetd do. One
//! that doesn't gets the class `user` like a person's desktop, so the
//! account decides there ([`Account::is_login_screen`]): display managers
//! draw the login screen as a system account of their own, one that signs
//! nobody in (neodeskapp/neodesk#1154).
//!
//! The rules use nothing but std, so their tests also run on their own:
//! `rustc --edition 2021 --test src/platform/linux/account.rs`.

/// An entry of the account database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

/// Login screen accounts that have a shell of their own on some
/// distributions, beside the ones without ([`signs_nobody_in`]).
const LOGIN_SCREEN_ACCOUNTS: &[&str] = &[
    "gdm",
    "gdm-greeter",
    "sddm",
    "lightdm",
    "lxdm",
    "plasmalogin",
    "greeter",
    "greetd",
    "_greetd",
    "cosmic-greeter",
];

impl Account {
    /// The account in a line of `getent passwd`.
    pub fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.trim_end().split(':').collect();
        let [name, _, uid, gid, _, home, shell] = fields[..] else {
            return None;
        };
        (!name.is_empty()).then_some(Self {
            name: name.to_owned(),
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            home: home.to_owned(),
            shell: shell.to_owned(),
        })
    }

    /// Whether a graphical session of this account is a login screen: a
    /// system account that signs nobody in, or that a display manager is
    /// known to use. A person's account with such a name is none, and
    /// neither is root's.
    pub fn is_login_screen(&self) -> bool {
        is_system_uid(self.uid)
            && (signs_nobody_in(&self.shell) || LOGIN_SCREEN_ACCOUNTS.contains(&self.name.as_str()))
    }
}

/// Whether `uid` is a system account's: below the first one of a person,
/// or one of the ranges systemd gives out while a service or a GDM login
/// screen runs.
fn is_system_uid(uid: u32) -> bool {
    matches!(uid, 1..=999 | 60578..=60705 | 61184..=65519)
}

/// Whether `shell` ends a sign-in at once.
fn signs_nobody_in(shell: &str) -> bool {
    matches!(shell.rsplit('/').next(), Some("nologin" | "false"))
}

/// Where getent is taken from, the first that exists.
pub const GETENT: &[&str] = &["/usr/bin/getent", "/bin/getent"];

/// The account `uid` from the output of `getent passwd <uid>` or the text
/// of /etc/passwd.
pub fn find(text: &str, uid: u32) -> Option<Account> {
    text.lines().filter_map(Account::parse).find(|account| account.uid == uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_login_screen(line: &str) -> bool {
        Account::parse(line).unwrap().is_login_screen()
    }

    #[test]
    fn a_login_screen_is_known_by_an_account_that_signs_nobody_in() {
        for line in [
            "lxdm:x:985:985:LXDE Display Manager:/var/lib/lxdm:/sbin/nologin",
            "lightdm:x:114:121:Light Display Manager:/var/lib/lightdm:/bin/false",
            // A display manager nobody listed here
            "newdm:x:973:973::/var/lib/newdm:/usr/bin/nologin",
            // greetd's account on a distribution that gives it a shell
            "greeter:x:970:970:Greetd greeter:/:/bin/bash",
            // The accounts GDM makes while its login screen runs
            "gdm-greeter-2:x:60579:60579:GDM Greeter:/:/usr/sbin/nologin",
        ] {
            assert!(is_login_screen(line), "{line}");
        }
        for line in [
            "anna:x:1000:1000:Anna:/home/anna:/bin/bash",
            // A person who took the name, and one whose shell was closed
            "greeter:x:1003:1003::/home/greeter:/bin/bash",
            "ben:x:1004:1004::/home/ben:/usr/sbin/nologin",
            // A directory account, a kiosk's system account with a shell
            "carla:*:1200600123:1200600513:Carla:/home/carla:/bin/bash",
            "kiosk:x:900:900::/var/lib/kiosk:/bin/bash",
            "root:x:0:0:root:/root:/bin/bash",
            "root:x:0:0:root:/root:/sbin/nologin",
        ] {
            assert!(!is_login_screen(line), "{line}");
        }
    }

    #[test]
    fn the_account_is_the_one_with_the_uid() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n+::::::\nanna:x:1000:1001:Anna,,,:/home/anna:/bin/zsh\n";
        let anna = find(passwd, 1000).unwrap();
        assert_eq!((anna.name.as_str(), anna.gid, anna.home.as_str(), anna.shell.as_str()), ("anna", 1001, "/home/anna", "/bin/zsh"));
        assert_eq!(find(passwd, 1001), None);
        assert_eq!(Account::parse("anna:x:1000"), None);
        assert_eq!(Account::parse("anna:x:no:1:::"), None);
    }
}
