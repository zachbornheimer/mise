//! What build scripts say, read without running them: versions written out as
//! text, and repositories. A script is a program, in Groovy or Kotlin, so what it
//! works out is not known here.
use std::ops::Range;

use regex::Regex;

use crate::cli::deps::upgrade::maven::repo::Package;

/// The name of something with a version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Name {
    Library(Package),
    Plugin(String),
}

impl Name {
    pub(super) fn plugin(id: &str) -> Option<Self> {
        Package::new(id, id).map(|package| Self::Plugin(package.group))
    }

    /// The one that `name`, as mise shows it, stands for.
    pub(super) fn parse(name: &str) -> Option<Self> {
        match Package::parse(name) {
            Some(package) => Some(Self::Library(package)),
            None => Self::plugin(name),
        }
    }

    /// Where it is in a repository. A plugin has a package that leads to it.
    pub(super) fn package(&self) -> Option<Package> {
        match self {
            Self::Library(package) => Some(package.clone()),
            Self::Plugin(id) => Package::new(id, &format!("{id}.gradle.plugin")),
        }
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Library(package) => package.fmt(f),
            Self::Plugin(id) => id.fmt(f),
        }
    }
}

/// A version written out in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub name: Name,
    pub version: String,
    pub span: Range<usize>,
}

/// Whether `text` is one version, and not a range or `latest.release`.
pub(super) fn is_version(text: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+');
    text.bytes().all(plain)
        && text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, 'v' | 'r'))
        && text.bytes().any(|b| b.is_ascii_digit())
        && !text.ends_with('+')
        && !text.to_ascii_uppercase().ends_with("-SNAPSHOT")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    /// What is between the quotes, whether it can have variables in it, and
    /// where it starts.
    Text(String, bool, usize),
    Mark(char),
}

/// The tokens of a script, without its comments.
fn tokens(source: &str) -> Vec<Token> {
    let mut tokens = vec![];
    let mut at = 0;
    while let Some(char) = source[at..].chars().next() {
        let rest = &source[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at += rest.find("*/").map_or(rest.len(), |end| end + 2);
        } else if char == '"' || char == '\'' {
            let long = [r#"""""#, "'''"].into_iter().find(|q| rest.starts_with(q));
            let quote = long.unwrap_or(&rest[..1]);
            let start = at + quote.len();
            let mut end = start;
            loop {
                let rest = &source[end..];
                if rest.is_empty() || rest.starts_with(quote) {
                    break;
                }
                if long.is_none() && rest.starts_with('\n') {
                    break;
                }
                let mut chars = rest.chars();
                let escaped = chars.next() == Some('\\');
                end += 1;
                if escaped {
                    end += chars.next().map_or(0, char::len_utf8);
                } else {
                    while !source.is_char_boundary(end) {
                        end += 1;
                    }
                }
            }
            let text = source[start..end].to_string();
            tokens.push(Token::Text(text, char == '"', start));
            at = (end + quote.len()).min(source.len());
            while !source.is_char_boundary(at) {
                at += 1;
            }
        } else if char.is_alphanumeric() || char == '_' {
            let is_word = |c: char| c.is_alphanumeric() || c == '_';
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_string()));
            at += end;
        } else {
            if !char.is_whitespace() || char == '\n' {
                tokens.push(Token::Mark(char));
            }
            at += char.len_utf8();
        }
    }
    tokens
}

/// The name that opens each block, such as `dependencies` for
/// `dependencies { .. }` and `maven` for `maven("..") { .. }`. For
/// `configure<Type> { .. }`, it is the type.
fn opener(tokens: &[Token]) -> &str {
    let mut depth = 0;
    for token in tokens.iter().rev() {
        match token {
            Token::Mark(')') => depth += 1,
            Token::Mark('(') => depth -= 1,
            Token::Word(word) if depth == 0 => return word,
            Token::Mark('\n' | '>') if depth == 0 => {}
            _ if depth == 0 => return "",
            _ => {}
        }
    }
    ""
}

/// The place after the block or the arguments that open at `at`.
fn closing(tokens: &[Token], at: usize) -> usize {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(at) {
        match token {
            Token::Mark('{' | '(' | '[') => depth += 1,
            Token::Mark('}' | ')' | ']') => {
                depth -= 1;
                if depth <= 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// The tokens inside the block or the arguments that open at `at`, and the place
/// after them. A script can be cut off before they close.
fn inside(tokens: &[Token], at: usize) -> (&[Token], usize) {
    let end = closing(tokens, at);
    let last = match tokens.get(end - 1) {
        Some(Token::Mark('}' | ')' | ']')) if end - 1 > at => end - 1,
        _ => end,
    };
    (&tokens[at + 1..last], end)
}

/// A variable that a script or gradle.properties sets to a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Variable {
    pub name: String,
    pub value: String,
    pub span: Range<usize>,
}

/// A version that a variable has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Named {
    pub name: Name,
    pub variable: String,
}

/// A repository that a script names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Declared {
    /// `mavenCentral`, `google`, `gradlePluginPortal`, `mavenLocal`, `maven`, or
    /// something mise does not know.
    pub kind: String,
    pub url: Option<String>,
    pub name: Option<String>,
    pub user: Option<Secret>,
    pub password: Option<Secret>,
    /// Whether the login is in properties named after the repository.
    pub login: bool,
    /// The groups and packages it is for, when it says so in a way mise can read.
    pub only: Option<Vec<Filter>>,
    /// The ones that do not come from it.
    pub never: Vec<Filter>,
    /// Whether these come from nowhere else.
    pub exclusive: bool,
    /// Whether it is for plugins.
    pub plugins: bool,
}

/// Where a part of a login is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Secret {
    Text(String),
    Variable(String),
    Property(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Filter {
    Group(String),
    Below(String),
    /// The groups that a regular expression matches.
    Like(String),
    Package(String, String),
}

impl Filter {
    pub(super) fn takes(&self, package: &Package) -> bool {
        match self {
            Self::Group(group) => package.group == *group,
            Self::Below(group) => {
                let rest = package.group.strip_prefix(group.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            }
            Self::Like(pattern) => {
                let pattern = Regex::new(&format!("^(?:{pattern})$"));
                pattern.is_ok_and(|pattern| pattern.is_match(&package.group))
            }
            Self::Package(group, artifact) => {
                package.group == *group && package.artifact == *artifact
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Script {
    pub found: Vec<Found>,
    pub named: Vec<Named>,
    pub variables: Vec<Variable>,
    pub repositories: Vec<Declared>,
}

/// The variable that is all of `text`, as `$name` or `${name}`.
fn variable(text: &str) -> Option<&str> {
    let name = text.strip_prefix('$')?;
    let name = name
        .strip_prefix('{')
        .map_or(Some(name), |name| name.strip_suffix('}'))?;
    let name = name.strip_prefix("rootProject.").unwrap_or(name);
    let name = name.strip_prefix("project.").unwrap_or(name);
    let name = name.strip_prefix("ext.").unwrap_or(name);
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    (!name.is_empty() && name.chars().all(is_name)).then_some(name)
}

impl Script {
    fn add(&mut self, name: Option<Name>, version: &str, dynamic: bool, start: usize) {
        let Some(name) = name else {
            return;
        };
        if is_version(version) {
            self.found.push(Found {
                name,
                version: version.to_string(),
                span: start..start + version.len(),
            });
        } else if let Some(variable) = variable(version).filter(|_| dynamic) {
            self.named.push(Named {
                name,
                variable: variable.to_string(),
            });
        }
    }

    /// What `value` says for the version of `name`.
    fn add_value(&mut self, name: Option<Name>, value: Option<&Token>) {
        match value {
            Some(Token::Text(text, dynamic, start)) => self.add(name, text, *dynamic, *start),
            Some(Token::Word(word)) => self.add(name, &format!("${word}"), true, 0),
            _ => {}
        }
    }

    pub(super) fn parse(source: &str) -> Self {
        let tokens = tokens(source);
        let mut script = Self::default();
        let mut blocks: Vec<String> = vec![];
        let mut at = 0;
        while at < tokens.len() {
            let token = &tokens[at];
            match token {
                Token::Mark('{') => blocks.push(opener(&tokens[..at]).to_string()),
                Token::Mark('}') => {
                    blocks.pop();
                }
                _ => {}
            }
            let within = |names: &[&str]| blocks.iter().any(|name| names.contains(&name.as_str()));
            if matches!(token, Token::Mark('{'))
                && blocks.last().is_some_and(|name| name == "repositories")
                // Where the project publishes to is not where it takes from.
                && !within(&["publishing", "PublishingExtension", "uploadArchives"])
            {
                let (inner, end) = inside(&tokens, at);
                let plugins = within(&["pluginManagement"]);
                let first = script.repositories.len();
                repositories(inner, &mut script.repositories);
                for repo in &mut script.repositories[first..] {
                    repo.plugins = plugins;
                }
                blocks.pop();
                at = end;
                continue;
            }
            // From another place, which can add anything.
            if let Token::Word(word) = token
                && word == "apply"
            {
                let line = tokens[at..].iter().take_while(|t| **t != Token::Mark('\n'));
                for token in line {
                    if let Token::Text(text, ..) = token
                        && text.starts_with("http")
                    {
                        script.repositories.push(Declared {
                            kind: format!("the script {text}"),
                            ..Default::default()
                        });
                    }
                }
            }
            if within(&[
                "dependencies",
                "constraints",
                "resolutionStrategy",
                "imports",
            ]) {
                script.dependency(&tokens, at);
            }
            if within(&["plugins"]) {
                script.plugin(&tokens, at);
            }
            script.variable(&tokens, at);
            at += 1;
        }
        script
    }

    fn dependency(&mut self, tokens: &[Token], at: usize) {
        match &tokens[at] {
            Token::Text(text, dynamic, start) => {
                let mut parts = text.splitn(3, ':');
                if let (Some(group), Some(artifact), Some(rest)) =
                    (parts.next(), parts.next(), parts.next())
                {
                    // A classifier or a type can follow.
                    let version = rest.split([':', '@']).next().unwrap_or_default();
                    let start = start + text.len() - rest.len();
                    let name = Package::new(group, artifact).map(Name::Library);
                    self.add(name, version, *dynamic, start);
                    return;
                }
                // implementation("group", "name", "version")
                if let [
                    Token::Mark('('),
                    Token::Text(group, ..),
                    Token::Mark(','),
                    Token::Text(name, ..),
                    Token::Mark(','),
                    version,
                    Token::Mark(')' | ','),
                ] = &tokens[at.saturating_sub(1)..(at + 6).min(tokens.len())]
                {
                    self.add_value(Package::new(group, name).map(Name::Library), Some(version));
                }
            }
            // group: "group", name: "name", version: "version"
            Token::Word(word) if word == "group" => {
                let line: Vec<_> = tokens[at..]
                    .iter()
                    .filter(|token| **token != Token::Mark('\n'))
                    .take(11)
                    .collect();
                if let [
                    _,
                    Token::Mark(':' | '='),
                    Token::Text(group, ..),
                    Token::Mark(','),
                    Token::Word(second),
                    Token::Mark(':' | '='),
                    Token::Text(name, ..),
                    Token::Mark(','),
                    Token::Word(third),
                    Token::Mark(':' | '='),
                    version,
                ] = line.as_slice()
                    && second == "name"
                    && third == "version"
                {
                    self.add_value(Package::new(group, name).map(Name::Library), Some(version));
                }
            }
            _ => {}
        }
    }

    /// `id("name") version "1.0"`, and `kotlin("jvm") version "1.0"`.
    fn plugin(&mut self, tokens: &[Token], at: usize) {
        let Token::Word(word) = &tokens[at] else {
            return;
        };
        let prefix = match word.as_str() {
            "id" => "",
            "kotlin" => "org.jetbrains.kotlin.",
            _ => return,
        };
        let line = tokens[at + 1..].iter();
        let line = line.take_while(|token| **token != Token::Mark('\n'));
        let mut line = line.filter(|token| !matches!(token, Token::Mark('(' | ')' | '.')));
        if let Some(Token::Text(id, ..)) = line.next()
            && line.next() == Some(&Token::Word("version".into()))
        {
            self.add_value(Name::plugin(&format!("{prefix}{id}")), line.next());
        }
    }

    /// `name = "value"`, `set("name", "value")` and `val name by extra("value")`.
    fn variable(&mut self, tokens: &[Token], at: usize) {
        let mut add = |name: &str, value: &str, start: usize| {
            self.variables.push(Variable {
                name: name.to_string(),
                value: value.to_string(),
                span: start..start + value.len(),
            });
        };
        let end = |at: usize| {
            let next = tokens.get(at);
            next.is_none_or(|next| matches!(next, Token::Mark('\n' | ';' | '}' | ',' | ']' | ')')))
        };
        match &tokens[at..] {
            [
                Token::Word(name),
                Token::Mark('=' | ':'),
                Token::Text(value, _, start),
                ..,
            ] if end(at + 3) => {
                add(name, value, *start);
            }
            // Something worked out, which makes the name one with two values.
            [Token::Word(name), Token::Mark('='), next, ..] if *next != Token::Mark('=') => {
                add(name, "", 0);
            }
            [
                Token::Word(set),
                Token::Mark('('),
                Token::Text(name, ..),
                Token::Mark(','),
                Token::Text(value, _, start),
                Token::Mark(')'),
                ..,
            ] if set == "set" => add(name, value, *start),
            [
                Token::Word(name),
                Token::Word(by),
                Token::Word(extra),
                Token::Mark('('),
                Token::Text(value, _, start),
                Token::Mark(')'),
                ..,
            ] if by == "by" && extra == "extra" => add(name, value, *start),
            _ => {}
        }
    }
}

/// The text that `tokens` say, when it is one that is written out.
fn text(tokens: &[Token]) -> Option<&str> {
    let mut texts = tokens.iter().filter_map(|token| match token {
        Token::Text(text, ..) => Some(text.as_str()),
        _ => None,
    });
    let first = texts.next()?;
    let plus = tokens.contains(&Token::Mark('+'));
    (texts.next().is_none() && !plus).then_some(first)
}

fn secret(tokens: &[Token]) -> Option<Secret> {
    let text = text(tokens)?.to_string();
    let calls = |names: &[&str]| {
        let mut tokens = tokens.iter();
        tokens.any(|token| matches!(token, Token::Word(word) if names.contains(&word.as_str())))
    };
    if calls(&["getenv", "environmentVariable"]) {
        Some(Secret::Variable(text))
    } else if calls(&["gradleProperty", "property", "findProperty", "providers"]) {
        Some(Secret::Property(text))
    } else {
        let mut others = tokens.iter().filter(|t| matches!(t, Token::Word(_)));
        others.next().is_none().then_some(Secret::Text(text))
    }
}

/// Reads the inside of a `repositories` block.
fn repositories(tokens: &[Token], found: &mut Vec<Declared>) {
    let mut at = 0;
    while at < tokens.len() {
        let Token::Word(kind) = &tokens[at] else {
            at += 1;
            continue;
        };
        // A variable for the lines below.
        if matches!(kind.as_str(), "val" | "var" | "def") {
            let rest = tokens[at..].iter();
            at += rest.take_while(|t| **t != Token::Mark('\n')).count();
            continue;
        }
        // The arguments, and the block, that belong to the word.
        let mut end = at + 1;
        let (mut args, mut body): (&[Token], &[Token]) = (&[], &[]);
        if tokens.get(end) == Some(&Token::Mark('(')) {
            let (inner, close) = inside(tokens, end);
            args = inner;
            end = close;
        }
        if tokens.get(end) == Some(&Token::Mark('{')) {
            let (inner, close) = inside(tokens, end);
            body = inner;
            end = close;
        }
        match kind.as_str() {
            // What these hold is read as if it were here.
            "if" | "else" => repositories(body, found),
            "exclusiveContent" => {
                let only = filters(body, "include");
                let first = found.len();
                for name in ["forRepository", "forRepositories"] {
                    if let Some((args, body)) = call(body, name) {
                        repositories(args, found);
                        repositories(body, found);
                    }
                }
                for repo in &mut found[first..] {
                    repo.exclusive = true;
                    repo.only.clone_from(&only);
                }
            }
            _ if end == at + 1 => {}
            _ => found.push(declared(kind, args, body)),
        }
        at = end;
    }
}

/// The arguments and the block of the call of `name` in `tokens`.
fn call<'a>(tokens: &'a [Token], name: &str) -> Option<(&'a [Token], &'a [Token])> {
    let at = tokens
        .iter()
        .position(|token| matches!(token, Token::Word(word) if word == name))?;
    let mut end = at + 1;
    let (mut args, mut body): (&[Token], &[Token]) = (&[], &[]);
    if tokens.get(end) == Some(&Token::Mark('(')) {
        let (inner, close) = inside(tokens, end);
        args = inner;
        end = close;
    }
    if tokens.get(end) == Some(&Token::Mark('{')) {
        let (inner, _) = inside(tokens, end);
        body = inner;
    }
    Some((args, body))
}

/// What the calls in `tokens` that start with `verb`, `include` or `exclude`, name,
/// or None when there are none, or one that mise cannot read.
fn filters(tokens: &[Token], verb: &str) -> Option<Vec<Filter>> {
    let mut filters = vec![];
    for (at, token) in tokens.iter().enumerate() {
        let Token::Word(word) = token else { continue };
        let Some(what) = word.strip_prefix(verb) else {
            continue;
        };
        let args = tokens[at + 1..].iter();
        let args = args.take_while(|t| !matches!(t, Token::Mark('\n' | ')' | ';' | '}')));
        let mut args = args.filter_map(|token| match token {
            Token::Text(text, dynamic, _) if !dynamic || !text.contains('$') => {
                Some(text.replace("\\\\", "\\"))
            }
            _ => None,
        });
        let first = args.next()?;
        filters.push(match what {
            "Group" => Filter::Group(first),
            "GroupAndSubgroups" => Filter::Below(first),
            "GroupByRegex" if Regex::new(&first).is_ok() => Filter::Like(first),
            "Module" => Filter::Package(first, args.next()?),
            _ => return None,
        });
    }
    (!filters.is_empty()).then_some(filters)
}

fn declared(kind: &str, args: &[Token], body: &[Token]) -> Declared {
    let mut repo = Declared {
        kind: kind.to_string(),
        url: text(args).map(str::to_string),
        only: filters(body, "include"),
        never: filters(body, "exclude").unwrap_or_default(),
        ..Default::default()
    };
    let mut depth = 0;
    for (at, token) in body.iter().enumerate() {
        match token {
            Token::Mark('{') => depth += 1,
            Token::Mark('}') => depth -= 1,
            _ => {}
        }
        let Token::Word(word) = token else { continue };
        let value = body[at + 1..].iter();
        let value = value.take_while(|t| !matches!(t, Token::Mark('\n' | ';' | '}' | '{')));
        let value: Vec<_> = value.cloned().collect();
        match word.as_str() {
            "url" | "setUrl" if depth == 0 => {
                repo.url = text(&value).map(str::to_string);
            }
            "name" if depth == 0 => repo.name = text(&value).map(str::to_string),
            "username" => repo.user = secret(&value),
            "password" => repo.password = secret(&value),
            "PasswordCredentials" => repo.login = true,
            _ => {}
        }
    }
    repo
}

/// The variables of a gradle.properties file.
pub(super) fn properties(source: &str) -> Vec<Variable> {
    let mut found = vec![];
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        let at = start;
        start += line.len();
        if line.trim_start().starts_with(['#', '!']) {
            continue;
        }
        let Some(split) = line.find(['=', ':']) else {
            continue;
        };
        let value = line[split + 1..].trim();
        let offset = split + 1 + line[split + 1..].len() - line[split + 1..].trim_start().len();
        found.push(Variable {
            name: line[..split].trim().to_string(),
            value: value.to_string(),
            span: at + offset..at + offset + value.len(),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(source: &str) -> (Vec<String>, Vec<String>) {
        let script = Script::parse(source);
        let found = script.found.iter().map(|found| {
            assert_eq!(source[found.span.clone()], found.version);
            format!("{} {}", found.name, found.version)
        });
        let named = script.named.iter();
        let named = named.map(|named| format!("{} {}", named.name, named.variable));
        (found.collect(), named.collect())
    }

    #[test]
    fn a_groovy_script_names_its_packages() {
        let source = r#"
plugins {
    id 'java' // id 'no' version '1.0'
    id 'com.diffplug.spotless' version '6.25.0' apply false
}
ext { log = '2.0.1' }
def junit = "5.10.0"
version = '1.2.3'
dependencies {
    implementation 'com.google.guava:guava:32.0-jre'
    implementation "org.slf4j:slf4j-api:$log"
    implementation "org.slf4j:slf4j-simple:${rootProject.ext.log}"
    /* implementation 'a:commented:1.0' */
    api group: 'org.apache', name: 'commons', version: '3.12'
    testImplementation platform("org.junit:junit-bom:$junit")
    runtimeOnly 'a:range:[1.0,2.0)'
    runtimeOnly 'a:open:1.+'
    runtimeOnly 'a:strict:1.0!!'
    runtimeOnly 'a:zip:1.1:sources@zip'
    implementation project(':lib')
}
println 'x:y:1.0'
"#;
        let (found, named) = found(source);
        assert_eq!(
            found,
            [
                "com.diffplug.spotless 6.25.0",
                "com.google.guava:guava 32.0-jre",
                "org.apache:commons 3.12",
                "a:zip 1.1",
            ]
        );
        assert_eq!(
            named,
            [
                "org.slf4j:slf4j-api log",
                "org.slf4j:slf4j-simple log",
                "org.junit:junit-bom junit"
            ]
        );
        let variables = Script::parse(source).variables;
        let log = variables.iter().find(|v| v.name == "log").unwrap();
        assert_eq!(&source[log.span.clone()], "2.0.1");
    }

    #[test]
    fn a_kotlin_script_names_its_packages() {
        let source = r#"
plugins {
    kotlin("jvm") version "2.0.0"
    id("org.shadow").version("8.1.1")
    alias(libs.plugins.spotless)
}
val ktor by extra("2.3.0")
dependencies {
    implementation("io.ktor:ktor-core:$ktor")
    implementation("com.acme", "lib", "1.4")
    implementation(group = "com.acme", name = "other", version = ktor)
}
"#;
        let (found, named) = found(source);
        assert_eq!(
            found,
            [
                "org.jetbrains.kotlin.jvm 2.0.0",
                "org.shadow 8.1.1",
                "com.acme:lib 1.4"
            ]
        );
        assert_eq!(named, ["io.ktor:ktor-core ktor", "com.acme:other ktor"]);
    }

    #[test]
    fn repositories_are_read() {
        let source = r#"
pluginManagement { repositories { gradlePluginPortal() } }
dependencyResolutionManagement {
    repositories {
        val corpUrl = providers.gradleProperty("corpUrl")
        mavenCentral { content { excludeGroupByRegex("com\\.corp.*") } }
        google { content { includeGroupAndSubgroups("androidx") } }
        maven("https://a.example/m2")
        maven {
            name = "corp"
            url = uri("https://corp.example/m2")
            credentials {
                username = System.getenv("CORP_USER")
                password = providers.gradleProperty("corpPassword").get()
            }
        }
        maven { url = uri(corpUrl) }
        exclusiveContent {
            forRepository { maven { url 'https://b.example' } }
            filter { includeModule("b", "c") }
        }
        corp()
    }
}
publishing { repositories { maven { url = "https://out.example" } } }
configure<PublishingExtension> { repositories { maven("https://out.example") } }
apply from: 'https://c.example/more.gradle'
"#;
        let repos = Script::parse(source).repositories;
        let kinds = repos.iter().map(|repo| repo.kind.as_str());
        assert_eq!(
            kinds.collect::<Vec<_>>(),
            [
                "gradlePluginPortal",
                "mavenCentral",
                "google",
                "maven",
                "maven",
                "maven",
                "maven",
                "corp",
                "the script https://c.example/more.gradle"
            ]
        );
        assert!(repos[0].plugins && !repos[1].plugins);
        assert_eq!(repos[2].only, Some(vec![Filter::Below("androidx".into())]));
        let corp = |name| repos[1].never[0].takes(&Package::parse(name).unwrap());
        assert!(corp("com.corp.x:a") && !corp("com.other:a") && !corp("org.com.corp:a"));
        assert_eq!(repos[3].url.as_deref(), Some("https://a.example/m2"));
        assert_eq!(repos[4].name.as_deref(), Some("corp"));
        assert_eq!(repos[4].user, Some(Secret::Variable("CORP_USER".into())));
        assert_eq!(
            repos[4].password,
            Some(Secret::Property("corpPassword".into()))
        );
        assert_eq!(repos[5].url, None);
        assert!(repos[6].exclusive);
        assert_eq!(repos[6].url.as_deref(), Some("https://b.example"));
        assert_eq!(
            repos[6].only,
            Some(vec![Filter::Package("b".into(), "c".into())])
        );
    }

    #[test]
    fn properties_are_read() {
        let source = "# a=1\nlog.version = 2.0\nother:3\n";
        let found = properties(source);
        assert_eq!(found.len(), 2);
        assert_eq!(&source[found[0].span.clone()], "2.0");
        assert_eq!(&source[found[1].span.clone()], "3");
    }

    #[test]
    fn a_script_that_is_cut_off_is_no_trouble() {
        for source in [
            "'",
            "\"é",
            "repositories {",
            "repositories { maven(",
            "/*",
            "'\\",
            "a = ",
        ] {
            Script::parse(source);
        }
    }
}
