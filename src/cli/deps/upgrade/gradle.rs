//! Updates the versions in Gradle builds: in version catalogs, in build scripts
//! that write them out, and of Gradle itself in the wrapper. mise reads the files
//! and never runs a build script, so what only Gradle can work out stays as it is.
mod catalog;
mod script;
mod version;
mod wrapper;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use eyre::Result;
use itertools::Itertools;
use jiff::Timestamp;

use self::script::{Declared, Filter, Found, Name, Script, Secret, Variable};
use self::wrapper::Wrapper;
use super::DepsUpgrade;
use super::maven::repo::{self, Login, Package, Place, Repo};
use super::maven::version as maven;
use super::pins::{self, Choice, Pin, Registry, Release, Rules};
use super::planner::{Plan, Planner, Takes};
use super::tools::Tools;
use super::xml;

const GOOGLE: &str = "https://dl.google.com/dl/android/maven2";
const PLUGINS: &str = "https://plugins.gradle.org/m2";
/// What stands for Gradle itself. No package has a name like it.
const GRADLE: &str = "gradle";

pub(super) struct Gradle;

#[async_trait(?Send)]
impl Planner for Gradle {
    fn name(&self) -> &'static str {
        "gradle"
    }

    fn title(&self) -> &'static str {
        "Update Gradle dependencies"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(!Project::read(root, &[])?.pins.is_empty())
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        // The project chooses the hosts, so none of them gets a netrc login.
        mise_util::untrusted_hosts::with_untrusted_url_scope(Box::pin(plan(root, opts))).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        Ok(pins::names(&Project::read(root, &opts.exclude_path)?.pins))
    }
}

/// A file that only Gradle can bring up to date with other versions.
fn is_lock(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "lockfile")
        || path.ends_with("gradle/verification-metadata.xml")
}

fn is_script(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.is_some_and(|name| name.ends_with(".gradle") || name.ends_with(".gradle.kts"))
}

/// Whether the build at a script has classes that can add repositories.
fn makes_plugins(path: &Path, source: &str) -> bool {
    path.parent().is_some_and(|dir| dir.ends_with("buildSrc"))
        || ["kotlin-dsl", "gradle-plugin", "gradleApi()"]
            .iter()
            .any(|sign| source.contains(sign))
}

#[derive(Default)]
struct Project {
    files: BTreeMap<PathBuf, String>,
    pins: Vec<Pin>,
    wrappers: BTreeMap<PathBuf, Wrapper>,
    repositories: Vec<Declared>,
    variables: Vec<Variable>,
    lock: Option<PathBuf>,
}

/// Whether a variable in the file at `path` can count in the one at `user`. A
/// project shares its own with the ones below it alone. A script with another
/// name can be applied to any.
fn reaches(path: &Path, user: &Path) -> bool {
    let of_project = |path: &Path| {
        let name = path.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| {
            name.starts_with("build.gradle")
                || name.starts_with("settings.gradle")
                || name == "gradle.properties"
        })
    };
    let dir = path.parent().unwrap_or(Path::new(""));
    !of_project(path) || !of_project(user) || user.starts_with(dir)
}

impl Project {
    fn read(root: &Path, exclude: &[PathBuf]) -> Result<Self> {
        let paths = super::ci::included(root, &[])?;
        let mut project = Self {
            lock: paths.iter().find(|path| is_lock(path)).cloned(),
            ..Self::default()
        };
        let mut pins = vec![];
        let mut named = vec![];
        let mut variables: Vec<(PathBuf, Variable)> = vec![];
        let mut plugin_dirs = vec![];
        for path in &paths {
            let is_catalog = path.to_string_lossy().ends_with(".versions.toml");
            let is_wrapper = path.ends_with("gradle/wrapper/gradle-wrapper.properties");
            let is_properties = path.ends_with("gradle.properties");
            if !is_catalog && !is_wrapper && !is_properties && !is_script(path) {
                continue;
            }
            let (text, is_editable) = match std::fs::read(root.join(path)) {
                Ok(bytes) => xml::decoded(bytes),
                Err(err) => {
                    warn_once!("not updating {}: {err}", path.display());
                    continue;
                }
            };
            let mut found = vec![];
            if is_catalog {
                match catalog::read(&text) {
                    Ok(read) => found = read,
                    Err(err) => warn_once!("not updating {}: {err}", path.display()),
                }
            } else if is_wrapper {
                if let Some(wrapper) = wrapper::read(&text) {
                    pins.push(Pin {
                        path: path.clone(),
                        span: wrapper.span.clone(),
                        version: wrapper.version.clone(),
                        packages: [GRADLE.to_string()].into(),
                    });
                    project.wrappers.insert(path.clone(), wrapper);
                }
            } else if is_properties {
                let read = script::properties(&text);
                variables.extend(read.into_iter().map(|variable| (path.clone(), variable)));
            } else {
                let script = Script::parse(&text);
                found = script.found;
                let uses = script.named.into_iter();
                named.extend(uses.map(|named| (path.clone(), named)));
                let read = script.variables.into_iter();
                variables.extend(read.map(|variable| (path.clone(), variable)));
                project.repositories.extend(script.repositories);
                if makes_plugins(path, &text) {
                    plugin_dirs.extend(path.parent().map(Path::to_owned));
                }
            }
            let found = found.into_iter().map(
                |Found {
                     name,
                     version,
                     span,
                 }| Pin {
                    path: path.clone(),
                    span,
                    version,
                    packages: [name.to_string()].into(),
                },
            );
            pins.extend(found);
            // What it says still counts for the other files.
            match is_editable {
                true => drop(project.files.insert(path.clone(), text)),
                false => warn_once!("not updating {}: it is not UTF-8", path.display()),
            }
        }
        for (user, named) in named {
            let same = variables.iter().filter(|(_, v)| v.name == named.variable);
            let mut defined = same.filter(|(path, _)| reaches(path, &user));
            // One that has several values is up to Gradle.
            if let (Some((path, variable)), None) = (defined.next(), defined.next())
                && script::is_version(&variable.value)
            {
                pins.push(Pin {
                    path: path.clone(),
                    span: variable.span.clone(),
                    version: variable.value.clone(),
                    packages: [named.name.to_string()].into(),
                });
            }
        }
        // A plugin of the project can add repositories to it.
        for path in &paths {
            let is_source = path
                .extension()
                .is_some_and(|ext| ext == "kt" || ext == "java" || ext == "groovy");
            if is_source
                && plugin_dirs.iter().any(|dir| path.starts_with(dir))
                && std::fs::read(root.join(path))
                    .is_ok_and(|bytes| xml::decoded(bytes).0.contains("repositories"))
            {
                project.repositories.push(Declared {
                    kind: format!("the one in {}", path.display()),
                    ..Declared::default()
                });
            }
        }
        pins.retain(|pin| {
            let mut excluded = exclude.iter();
            !excluded.any(|p| pin.path.starts_with(p.strip_prefix(".").unwrap_or(p)))
                && project.files.contains_key(&pin.path)
        });
        project.pins = pins::merged(pins);
        project.variables = variables
            .into_iter()
            .map(|(_, variable)| variable)
            .collect();
        Ok(project)
    }
}

/// A repository, and what it is for.
struct Source {
    repo: Repo,
    only: Option<Vec<Filter>>,
    never: Vec<Filter>,
    exclusive: bool,
}

/// The repositories of the project.
struct Repos {
    libraries: Vec<Source>,
    plugins: Vec<Source>,
    /// Maven's folder on this machine, when the project uses it.
    local: Option<PathBuf>,
}

/// The value of the property `name`, which Gradle looks for in the environment,
/// then in the user's gradle.properties, then in the project's.
fn property(name: &str, tools: &Tools, own: &[Variable], shared: &[Variable]) -> Option<String> {
    let find = |variables: &[Variable]| {
        let mut named = variables.iter().filter(|variable| variable.name == name);
        let first = named.next()?;
        named.next().is_none().then(|| first.value.clone())
    };
    tools
        .var(&format!("ORG_GRADLE_PROJECT_{name}"))
        .or_else(|| find(own))
        .or_else(|| find(shared))
}

/// `text` with the variables in it, such as `$host` and `${host}`, written out.
fn expanded(text: &str, value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut expanded = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('$') {
        expanded.push_str(before);
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        let (name, after) = match after.strip_prefix('{') {
            Some(after) => after.split_once('}')?,
            None => after.split_at(after.find(|c| !is_name(c)).unwrap_or(after.len())),
        };
        expanded.push_str(&value(name)?);
        rest = after;
    }
    expanded.push_str(rest);
    Some(expanded)
}

impl Repos {
    fn read(project: &Project, tools: &Tools) -> Self {
        let home = tools
            .var("GRADLE_USER_HOME")
            .map_or_else(|| crate::dirs::HOME.join(".gradle"), PathBuf::from);
        let own = std::fs::read(home.join("gradle.properties")).unwrap_or_default();
        let (own, _) = xml::decoded(own);
        let own = script::properties(&own);
        let value = |name: &str| property(name, tools, &own, &project.variables);
        let mut declared = project.repositories.clone();
        // Scripts of the user can add repositories to every project.
        let scripts = std::fs::read_dir(home.join("init.d")).into_iter().flatten();
        let scripts = scripts.flatten().map(|entry| entry.path());
        let scripts = scripts.chain(["init.gradle", "init.gradle.kts"].map(|name| home.join(name)));
        for path in scripts.filter(|path| is_script(path)).sorted() {
            if let Ok(bytes) = std::fs::read(&path) {
                declared.extend(Script::parse(&xml::decoded(bytes).0).repositories);
            }
        }
        let mut repos = Self {
            libraries: vec![],
            plugins: vec![],
            local: None,
        };
        for declared in declared {
            let url = |default: &str| match &declared.url {
                Some(url) => expanded(url, &value).unwrap_or_else(|| url.clone()),
                None => default.to_string(),
            };
            let mut repo = match declared.kind.as_str() {
                "mavenCentral" => Repo::new("mavenCentral", &url(repo::CENTRAL)),
                "google" => Repo::new("google", &url(GOOGLE)),
                "gradlePluginPortal" => Repo::new("gradlePluginPortal", &url(PLUGINS)),
                "mavenLocal" => {
                    repos.local = Some(crate::dirs::HOME.join(".m2/repository"));
                    continue;
                }
                "maven" => {
                    let name = declared.name.as_deref().unwrap_or("maven");
                    let what = "its address is not written out in the build script";
                    Repo::new(name, &url(what))
                }
                other => Repo {
                    id: other.to_string(),
                    place: Place::Unknown("mise reads only Maven repositories".into()),
                    login: Login::default(),
                },
            };
            let secret = |secret: &Secret| match secret {
                Secret::Text(text) => expanded(text, &value),
                Secret::Variable(name) => tools.var(name),
                Secret::Property(name) => value(name),
            };
            let mut user = declared.user.as_ref().and_then(secret);
            let mut password = declared.password.as_ref().and_then(secret);
            if declared.login
                && let Some(name) = &declared.name
            {
                user = user.or_else(|| value(&format!("{name}Username")));
                password = password.or_else(|| value(&format!("{name}Password")));
            }
            if let (Some(user), Some(password)) = (user, password) {
                repo.login = Login::basic(&user, &password);
            }
            let list = match declared.plugins {
                true => &mut repos.plugins,
                false => &mut repos.libraries,
            };
            list.push(Source {
                repo,
                only: declared.only,
                never: declared.never,
                exclusive: declared.exclusive,
            });
        }
        if repos.plugins.is_empty() {
            repos.plugins.push(Source {
                repo: Repo::new("gradlePluginPortal", PLUGINS),
                only: None,
                never: vec![],
                exclusive: false,
            });
        }
        repos
    }

    /// The repositories that can have `name`, or None to leave it alone.
    fn of(&self, name: &Name, package: &Package) -> Option<Vec<Repo>> {
        if let Some(local) = &self.local
            && local
                .join(package.dir())
                .join("maven-metadata-local.xml")
                .exists()
        {
            warn_once!("keeping {name}: it was built on this machine, for mavenLocal()");
            return None;
        }
        let sources = match name {
            Name::Library(_) => &self.libraries,
            Name::Plugin(_) => &self.plugins,
        };
        let takes = |source: &&Source| {
            let only = source.only.as_ref();
            !source.never.iter().any(|filter| filter.takes(package))
                && only.is_none_or(|only| only.iter().any(|filter| filter.takes(package)))
        };
        let sources = sources.iter().filter(takes).collect_vec();
        let exclusive = sources.iter().any(|source| source.exclusive);
        let sources = sources.iter().filter(|s| !exclusive || s.exclusive);
        let mut repos: Vec<Repo> = vec![];
        for source in sources {
            if !repos.contains(&source.repo) {
                repos.push(source.repo.clone());
            }
        }
        if repos.is_empty() {
            warn_once!("keeping {name}: the build scripts name no repository for it");
            return None;
        }
        Some(repos)
    }

    fn find(&self, name: &str) -> Option<(Vec<Repo>, Package)> {
        let name = Name::parse(name)?;
        let package = name.package()?;
        Some((self.of(&name, &package)?, package))
    }
}

#[async_trait(?Send)]
impl Registry for Repos {
    async fn releases(&self, _pin: &Pin, name: &str) -> Result<Option<Vec<Release>>> {
        if name == GRADLE {
            return Ok(Some(wrapper::releases().await?));
        }
        match self.find(name) {
            Some((repos, package)) => repo::releases(&repos, &package).await,
            None => Ok(None),
        }
    }

    async fn published(
        &self,
        _pin: &Pin,
        name: &str,
        release: &Release,
    ) -> Result<Option<Timestamp>> {
        if name == GRADLE {
            return Ok(release.published);
        }
        match self.find(name) {
            Some((repos, package)) => repo::published(&repos, &package, &release.version).await,
            None => Ok(None),
        }
    }

    fn compare(&self, a: &str, b: &str) -> Ordering {
        version::order(a, b)
    }

    fn follows(&self, from: &str, to: &str) -> bool {
        version::order(to, from).is_gt() && maven::suits(from, to)
    }

    fn breaking(&self, from: &str, to: &str) -> bool {
        maven::breaking(from, to)
    }
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut project = Project::read(root, &opts.exclude_path)?;
    let rules = Rules::new(opts)?;
    rules.check_named(&project.pins)?;
    if let Some(lock) = &project.lock {
        let all = project.pins.len();
        let wrappers = &project.wrappers;
        project.pins.retain(|pin| wrappers.contains_key(&pin.path));
        if project.pins.len() < all {
            warn_once!(
                "not updating Gradle dependencies: {} would have to change too, and only Gradle can do that, by running the build scripts",
                lock.display()
            );
        }
    }
    if project.pins.is_empty() {
        return Ok(Plan::default());
    }
    let tools = Tools::load(opts.pr).await?;
    let repos = Repos::read(&project, &tools);
    let (files, pins) = (&project.files, &project.pins);
    let choices = rules.choices(pins, &repos).await?;
    let mut plan = pins::plan(root, files, pins, &choices, &repos);
    let mut edited = pins::edited(files, pins, &choices);
    for (pin, choice) in pins.iter().zip(&choices) {
        if let (Choice::Move(release), Some(wrapper)) = (choice, project.wrappers.get(&pin.path))
            && let Some(text) = edited.remove(&pin.path)
        {
            let text = wrapper.with_checksum(text, &release.version).await?;
            plan.edit(root, &pin.path, files[&pin.path].clone(), text);
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(files: &[(&str, &str)]) -> Project {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Project::read(dir.path(), &[]).unwrap()
    }

    fn pins(project: &Project) -> Vec<String> {
        let pins = project.pins.iter().map(|pin| {
            assert_eq!(project.files[&pin.path][pin.span.clone()], pin.version);
            let path = pin.path.to_string_lossy().replace('\\', "/");
            format!("{path} {} {}", pin.packages.iter().join(","), pin.version)
        });
        pins.collect()
    }

    #[test]
    fn a_variable_is_followed_when_one_place_sets_it() {
        let app = r#"dependencies { implementation("a:x:$a"); implementation("b:y:$b") }"#;
        let project = read(&[
            ("gradle.properties", "a=1.0\n"),
            ("app/build.gradle.kts", app),
            (
                "lib/build.gradle.kts",
                r#"dependencies { implementation("a:z:$a") }"#,
            ),
            ("one.gradle", "ext.b = '1.0'"),
            ("two.gradle", "ext.b = '2.0'"),
        ]);
        assert_eq!(pins(&project), ["gradle.properties a:x,a:z 1.0"]);
    }

    #[test]
    fn a_variable_of_another_project_does_not_count() {
        let app = r#"dependencies { implementation("a:x:$a") }"#;
        let with = |path: &str| {
            let text = match path.ends_with(".properties") {
                true => "a = 1.0\n",
                false => "ext.a = '1.0'\n",
            };
            let files = [("app/build.gradle.kts", app), (path, text)];
            pins(&read(&files)).len()
        };
        assert_eq!(with("lib/build.gradle"), 0);
        assert_eq!(with("lib/gradle.properties"), 0);
        assert_eq!(with("build.gradle"), 1);
        assert_eq!(with("lib/versions.gradle"), 1);
    }

    #[test]
    fn a_plugin_of_the_project_can_add_repositories() {
        let class = "class P : Plugin<Project> { fun apply() { project.repositories.corp() } }";
        let of = |build: &str| {
            let files = [
                ("logic/build.gradle.kts", build),
                ("logic/src/main/kotlin/P.kt", class),
            ];
            read(&files).repositories.len()
        };
        assert_eq!(of("plugins { `kotlin-dsl` }"), 1);
        assert_eq!(of("plugins { application }"), 0);
    }

    #[test]
    fn only_gradle_refreshes_a_lock() {
        for path in [
            "app/gradle.lockfile",
            "buildscript-gradle.lockfile",
            "gradle/dependency-locks/compile.lockfile",
            "gradle/verification-metadata.xml",
        ] {
            assert!(is_lock(Path::new(path)), "{path}");
        }
        assert!(!is_lock(Path::new("gradle/libs.versions.toml")));
    }

    fn sources(script: &str) -> Vec<Source> {
        let declared = Script::parse(script).repositories.into_iter();
        let sources = declared.map(|declared| Source {
            repo: Repo::new(
                &declared.kind,
                declared.url.as_deref().unwrap_or(repo::CENTRAL),
            ),
            only: declared.only,
            never: declared.never,
            exclusive: declared.exclusive,
        });
        sources.collect()
    }

    #[test]
    fn an_exclusive_repository_is_the_only_one() {
        let repos = Repos {
            libraries: sources(
                r#"repositories {
                    mavenCentral()
                    exclusiveContent {
                        forRepository { maven("https://corp.example/m2") }
                        filter { includeGroup("com.corp") }
                    }
                }"#,
            ),
            plugins: vec![],
            local: None,
        };
        let ids = |name: &str| {
            let (repos, _) = repos.find(name).unwrap();
            repos.into_iter().map(|repo| repo.id).collect_vec()
        };
        assert_eq!(ids("com.corp:lib"), ["maven"]);
        assert_eq!(ids("org.other:lib"), ["mavenCentral"]);
    }

    #[test]
    fn an_address_can_have_variables() {
        let value = |name: &str| (name == "host").then(|| "corp.example".to_string());
        assert_eq!(
            expanded("https://${host}/m2", &value).as_deref(),
            Some("https://corp.example/m2")
        );
        assert_eq!(
            expanded("https://$host/m2", &value).as_deref(),
            Some("https://corp.example/m2")
        );
        assert_eq!(expanded("https://$other/m2", &value), None);
    }

    #[test]
    fn only_the_order_of_gradle_counts() {
        let repos = Repos {
            libraries: vec![],
            plugins: vec![],
            local: None,
        };
        // To Maven, a release is the same as one without a word, and sp is newer.
        assert!(repos.follows("1.0-ga", "1.0"));
        assert!(repos.follows("1.0-sp", "1.0"));
        assert!(!repos.follows("1.0", "1.0-sp"));
        assert!(!repos.follows("1.0", "1.1-rc-1"));
    }
}
