//! `systemctl enable` and the like: links in /etc/systemd/system.

use crate::config::{LoadState, UnitConfig};
use crate::unitfile::{Found, Paths};
use crate::{builtin, names};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

pub struct Installer<'a> {
    pub paths: &'a Paths,
    /// The directory that gets the links.
    pub target: PathBuf,
    /// Replace files and links that are in the way.
    pub force: bool,
    /// What was done, for the user.
    pub messages: Vec<String>,
}

fn explain(path: &Path, error: &io::Error) -> String {
    format!("{}: {error}", path.display())
}

impl Installer<'_> {
    /// What `[Install]` says, and the unit's file.
    fn load(&self, name: &str) -> Result<(UnitConfig, PathBuf), String> {
        let path = match self.paths.find(name) {
            Found::File { path, .. } => path,
            Found::BuiltIn { .. } => PathBuf::from(builtin::PATH),
            Found::Masked { .. } => return Err(format!("Unit {name} is masked")),
            Found::Missing { .. } => return Err(format!("Unit {name} does not exist")),
        };
        let (config, state) = UnitConfig::load(self.paths, name, Path::new("/run/rustysd"));
        match state {
            LoadState::Error(why) => Err(format!("Unit {name}: {why}")),
            _ => Ok((config, path)),
        }
    }

    fn link(&mut self, link: &Path, file: &Path) -> Result<(), String> {
        let fail = |error: &io::Error| explain(link, error);
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).map_err(|error| explain(parent, &error))?;
        }
        if let Ok(old) = fs::read_link(link) {
            if old == file {
                return Ok(());
            }
            let same = old.file_name() == file.file_name() && old != Path::new("/dev/null");
            if !same && !self.force {
                let text = "it exists and is a link to";
                return Err(format!("{}: {text} {}", link.display(), old.display()));
            }
            fs::remove_file(link).map_err(|error| fail(&error))?;
        } else if fs::symlink_metadata(link).is_ok() {
            if !self.force {
                return Err(format!("File '{}' already exists", link.display()));
            }
            fs::remove_file(link).map_err(|error| fail(&error))?;
        }
        symlink(file, link).map_err(|error| fail(&error))?;
        let text = format!(
            "Created symlink '{}' → '{}'.",
            link.display(),
            file.display()
        );
        self.messages.push(text);
        Ok(())
    }

    fn unlink(&mut self, link: &Path) -> Result<(), String> {
        fs::remove_file(link).map_err(|error| explain(link, &error))?;
        self.messages.push(format!("Removed '{}'.", link.display()));
        if let Some(parent) = link.parent().filter(|parent| *parent != self.target) {
            // Only if nothing else is in it.
            let _ = fs::remove_dir(parent);
        }
        Ok(())
    }

    /// True if there was something to enable.
    pub fn enable(&mut self, name: &str) -> Result<bool, String> {
        let mut seen = vec![name.to_string()];
        let mut index = 0;
        let mut any = false;
        while let Some(name) = seen.get(index).cloned() {
            index += 1;
            let (config, file) = self.load(&name)?;
            let install = config.install;
            // A template is enabled as its default instance.
            let real = match (names::is_template(&name), &install.default_instance) {
                (true, Some(instance)) => names::with_instance(&name, instance),
                _ => name.clone(),
            };
            let targets = install
                .wanted_by
                .iter()
                .map(|target| (target, "wants"))
                .chain(
                    install
                        .required_by
                        .iter()
                        .map(|target| (target, "requires")),
                );
            for (target, kind) in targets {
                if !names::is_valid(target) {
                    return Err(format!("Unit {name}: no name of a unit: {target}"));
                }
                if names::is_template(&real) {
                    let text = "is a template and has no default instance";
                    return Err(format!("Unit {name} {text}"));
                }
                let link = self.target.join(format!("{target}.{kind}")).join(&real);
                self.link(&link, &file)?;
                any = true;
            }
            for alias in &install.alias {
                if !names::is_valid(alias) || names::kind(alias) != names::kind(&name) {
                    return Err(format!("Unit {name}: no name for an alias: {alias}"));
                }
                self.link(&self.target.join(alias), &file)?;
                any = true;
            }
            for also in install.also {
                if names::is_valid(&also) && !seen.contains(&also) {
                    seen.push(also);
                }
            }
        }
        Ok(any)
    }

    pub fn disable(&mut self, name: &str) -> Result<(), String> {
        let mut seen = vec![name.to_string()];
        let mut index = 0;
        while let Some(name) = seen.get(index).cloned() {
            index += 1;
            // A unit whose file is gone can still have links.
            if let Ok((config, _)) = self.load(&name) {
                for also in config.install.also {
                    if names::is_valid(&also) && !seen.contains(&also) {
                        seen.push(also);
                    }
                }
            }
            for link in self.paths.links_to(&name) {
                // Links of packages are not ours to remove.
                if link.starts_with(&self.target) {
                    self.unlink(&link)?;
                }
            }
        }
        Ok(())
    }

    pub fn mask(&mut self, name: &str) -> Result<(), String> {
        if !names::is_valid(name) {
            return Err(format!("{name} is no name of a unit"));
        }
        self.link(&self.target.join(name), Path::new("/dev/null"))
    }

    pub fn unmask(&mut self, name: &str) -> Result<(), String> {
        let link = self.target.join(name);
        if fs::read_link(&link).is_ok_and(|to| to == Path::new("/dev/null")) {
            self.unlink(&link)?;
        }
        Ok(())
    }

    pub fn set_default(&mut self, name: &str) -> Result<(), String> {
        if names::kind(name) != "target" {
            return Err(format!("{name} is no target"));
        }
        let (_, file) = self.load(name)?;
        let file = if file == Path::new(builtin::PATH) {
            // A link needs only the name, and the built-in unit is found by it.
            Path::new("/usr/lib/systemd/system").join(name)
        } else {
            file
        };
        self.force = true;
        self.link(&self.target.join("default.target"), &file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Place {
        base: PathBuf,
        paths: Paths,
    }

    impl Place {
        fn new(units: &[(&str, &str)]) -> Place {
            let base = std::env::temp_dir().join(format!("rsd-{}", crate::sys::random_id()));
            fs::create_dir_all(base.join("lib")).unwrap();
            for (name, text) in units {
                fs::write(base.join("lib").join(name), text).unwrap();
            }
            let paths = Paths {
                directories: vec![base.join("etc"), base.join("lib")],
            };
            Place { base, paths }
        }

        fn installer(&self) -> Installer<'_> {
            Installer {
                paths: &self.paths,
                target: self.base.join("etc"),
                force: false,
                messages: Vec::new(),
            }
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn enabling_and_disabling() {
        let place = Place::new(&[
            (
                "a.service",
                "[Install]\nWantedBy=multi-user.target\nAlias=b.service\nAlso=a.socket\n",
            ),
            ("a.socket", "[Install]\nRequiredBy=sockets.target\n"),
            ("s.service", "[Service]\nExecStart=/bin/x\n"),
        ]);
        let mut installer = place.installer();
        assert!(installer.enable("a.service").unwrap());
        assert_eq!(installer.messages.len(), 3);
        assert!(installer.messages[0].starts_with("Created symlink '"));
        assert_eq!(place.paths.state("a.service"), "enabled");
        assert_eq!(place.paths.state("a.socket"), "enabled");
        assert_eq!(place.paths.state("b.service"), "alias");
        assert_eq!(
            place.paths.linked("sockets.target", "requires"),
            ["a.socket"]
        );
        // A second time there is nothing to do.
        let mut installer = place.installer();
        assert!(installer.enable("a.service").unwrap());
        assert!(installer.messages.is_empty());
        installer.disable("a.service").unwrap();
        assert_eq!(installer.messages.len(), 3);
        assert_eq!(place.paths.state("a.service"), "disabled");
        assert!(!place.base.join("etc/multi-user.target.wants").exists());
        assert!(!installer.enable("s.service").unwrap());
        assert!(installer.enable("nosuch.service").is_err());
    }

    #[test]
    fn templates_need_an_instance() {
        let place = Place::new(&[
            ("t@.service", "[Install]\nWantedBy=getty.target\n"),
            (
                "d@.service",
                "[Install]\nWantedBy=getty.target\nDefaultInstance=one\n",
            ),
            ("k@.service", "[Install]\nWantedBy=%i.target\n"),
        ]);
        let mut installer = place.installer();
        assert!(installer.enable("t@.service").is_err());
        installer.enable("t@tty1.service").unwrap();
        installer.enable("d@.service").unwrap();
        installer.enable("k@x.service").unwrap();
        assert_eq!(
            place.paths.linked("getty.target", "wants"),
            ["d@one.service", "t@tty1.service"]
        );
        assert_eq!(place.paths.linked("x.target", "wants"), ["k@x.service"]);
        installer.disable("t@tty1.service").unwrap();
        assert_eq!(
            place.paths.linked("getty.target", "wants"),
            ["d@one.service"]
        );
    }

    #[test]
    fn masking_and_the_default_target() {
        let place = Place::new(&[("a.service", "[Service]\nExecStart=/bin/x\n")]);
        let mut installer = place.installer();
        installer.mask("a.service").unwrap();
        assert_eq!(place.paths.state("a.service"), "masked");
        assert!(installer.enable("a.service").is_err());
        installer.unmask("a.service").unwrap();
        assert_eq!(place.paths.state("a.service"), "static");
        installer.set_default("graphical.target").unwrap();
        installer.set_default("multi-user.target").unwrap();
        assert!(installer.set_default("a.service").is_err());
        assert!(matches!(
            place.paths.find("default.target"),
            Found::BuiltIn { name } if name == "multi-user.target"
        ));
        fs::write(place.base.join("etc/x.service"), "text").unwrap();
        assert!(place.installer().mask("x.service").is_err());
    }
}
