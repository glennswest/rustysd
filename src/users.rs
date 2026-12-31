//! /etc/passwd and /etc/group. The program is static, and there is no NSS.

use std::fs;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

fn parse_user(line: &str) -> Option<User> {
    let mut fields = line.split(':');
    let name = fields.next().filter(|name| !name.is_empty())?.to_string();
    fields.next()?;
    let uid = fields.next()?.parse().ok()?;
    let gid = fields.next()?.parse().ok()?;
    fields.next()?;
    let home = fields.next()?.to_string();
    let shell = fields.next().unwrap_or("").to_string();
    Some(User {
        name,
        uid,
        gid,
        home,
        shell,
    })
}

/// Name, GID and members.
fn parse_group(line: &str) -> Option<(&str, u32, &str)> {
    let mut fields = line.split(':');
    let name = fields.next().filter(|name| !name.is_empty())?;
    fields.next()?;
    let gid = fields.next()?.parse().ok()?;
    Some((name, gid, fields.next().unwrap_or("")))
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn find_user(passwd: &str, wanted: &str) -> Option<User> {
    let mut users = passwd.lines().filter_map(parse_user);
    match wanted.parse::<u32>() {
        Ok(uid) => users.find(|user| user.uid == uid).or_else(|| {
            // A number needs no account.
            Some(User {
                name: wanted.to_string(),
                uid,
                gid: uid,
                home: "/".to_string(),
                shell: String::new(),
            })
        }),
        Err(_) => users.find(|user| user.name == wanted),
    }
}

fn find_group(groups: &str, wanted: &str) -> Option<u32> {
    match wanted.parse::<u32>() {
        Ok(gid) => Some(gid),
        Err(_) => groups
            .lines()
            .filter_map(parse_group)
            .find(|(name, ..)| *name == wanted)
            .map(|(_, gid, _)| gid),
    }
}

/// By name or number.
pub fn user(wanted: &str) -> Option<User> {
    user_in(Path::new("/"), wanted)
}

pub fn group(wanted: &str) -> Option<u32> {
    group_in(Path::new("/"), wanted)
}

/// A user of the system below `root`.
pub fn user_in(root: &Path, wanted: &str) -> Option<User> {
    find_user(&read(root.join("etc/passwd")), wanted)
}

pub fn group_in(root: &Path, wanted: &str) -> Option<u32> {
    find_group(&read(root.join("etc/group")), wanted)
}

/// The groups that name the user as a member, besides the user's own.
pub fn groups_of(name: &str) -> Vec<u32> {
    groups_in(&read("/etc/group"), name)
}

fn groups_in(groups: &str, name: &str) -> Vec<u32> {
    groups
        .lines()
        .filter_map(parse_group)
        .filter(|(.., members)| members.split(',').any(|member| member == name))
        .map(|(_, gid, _)| gid)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str =
        "root:x:0:0:root:/root:/bin/sh\nbroken\n:x:1:1::/:\nweb:x:80:81:Web:/srv:/bin/false\n";
    const GROUP: &str = "root:x:0:\nweb:x:81:\nadm:x:4:web,root\nbad:x:y:\n";

    #[test]
    fn users_and_groups() {
        let web = find_user(PASSWD, "web").unwrap();
        assert_eq!((web.uid, web.gid, web.home.as_str()), (80, 81, "/srv"));
        assert_eq!(find_user(PASSWD, "80").unwrap().name, "web");
        assert_eq!(find_user(PASSWD, "4242").unwrap().uid, 4242);
        assert_eq!(find_user(PASSWD, "nobody"), None);
        assert_eq!(find_group(GROUP, "adm"), Some(4));
        assert_eq!(find_group(GROUP, "7"), Some(7));
        assert_eq!(find_group(GROUP, "bad"), None);
        assert_eq!(groups_in(GROUP, "web"), [4]);
    }
}
