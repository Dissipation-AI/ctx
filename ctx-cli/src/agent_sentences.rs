//! Sentences about agents' accounts. ctx switches to an agent and sets up its own hooks and skills
//! inside one; the accounts themselves (making, sharing, limiting, locking) and the spaces they
//! work in are `ctx-fence`'s, and its sentences typed at ctx are answered with where they go.
//!
//! These share verbs with the main grammar (`remove`, `show`, `rename`) but have their own shape,
//! `<verb> agent "<name>" …`, so they're read here first and fall through to the main grammar when
//! the words don't start that way.

use crate::parse::{Format, ParseError, Token, quote};

#[derive(Clone, Debug, PartialEq)]
pub enum AgentCommand {
    /// A tab as the agent, in its own server; with `tab`, in that tab's place (it closes if it's
    /// idle).
    Switch { name: String, tab: Option<u64> },
    /// ctx's hooks and skills for each agent program on its PATH, installed as the agent.
    SetUp { name: String },
    /// A sentence of ctx-fence's, as it takes it (without the program's name).
    Fence { sentence: String },
}

/// Example sentences with what they do, for `ctx help`, docs/grammar.md and tests.
pub const EXAMPLES: &[(&str, &str)] = &[
    (
        "ctx switch to agent \"email-agent\"",
        "A tab as the agent, in its own ctx server and its home (like su). In a ctx tab it opens beside this one; in any other terminal, this terminal becomes it.",
    ),
    (
        "ctx switch tab 5 to agent \"email-agent\"",
        "The agent's tab opens in tab 5's place, and tab 5 closes if nothing is running in it.",
    ),
    (
        "ctx set up agent \"email-agent\"",
        "Install ctx's hooks and skills for each agent program it can run (again after you add or update one).",
    ),
];

pub struct Parsed {
    pub command: AgentCommand,
    pub format: Format,
    pub canonical: String,
}

pub(crate) fn words(tokens: &[Token]) -> Vec<String> {
    tokens.iter().map(|t| t.text.to_lowercase()).collect()
}

/// Take `as json`/`as toon` off the end.
pub(crate) fn take_format(tokens: &mut Vec<Token>) -> Result<Format, ParseError> {
    let n = tokens.len();
    if n >= 2 && tokens[n - 2].text.eq_ignore_ascii_case("as") {
        let f = match tokens[n - 1].text.to_lowercase().as_str() {
            "json" => Format::Json,
            "toon" => Format::Toon,
            "text" => Format::Text,
            other => return Err(ParseError::new(format!("`as` takes json or toon, not \"{other}\"."))),
        };
        tokens.truncate(n - 2);
        return Ok(f);
    }
    Ok(Format::Text)
}

pub(crate) fn name_at(tokens: &[Token], i: usize, what: &str, example: &str) -> Result<String, ParseError> {
    match tokens.get(i) {
        Some(t) if !t.text.is_empty() => Ok(t.text.clone()),
        _ => Err(ParseError::new(format!("Which {what}? `{example}`"))),
    }
}

pub(crate) fn no_more(tokens: &[Token], from: usize) -> Result<(), ParseError> {
    match tokens.get(from) {
        None => Ok(()),
        Some(t) => Err(ParseError::new(format!("I don't know what \"{}\" means here.", t.text))),
    }
}

/// Read an agent sentence; `None` when the words aren't one (the main grammar takes them).
pub fn parse(tokens: &[Token]) -> Option<Result<Parsed, ParseError>> {
    let w = words(tokens);
    let first = w.first()?.as_str();
    let second = w.get(1).map(String::as_str);
    let third = w.get(2).map(String::as_str);
    let fences = match first {
        "make" | "remove" => matches!(second, Some("agent" | "space" | "project" | "service" | "person")),
        "rename" | "show" | "limit" | "lock" | "unlock" | "colour" => second == Some("agent"),
        "list" => second == Some("spaces"),
        "allow" | "forbid" => true,
        _ => false,
    };
    let ours = first == "switch" || first == "set" && second == Some("up") && third == Some("agent");
    if !ours && !fences {
        return None;
    }
    let mut tokens = tokens.to_vec();
    Some(take_format(&mut tokens).and_then(|format| {
        if fences {
            let sentence = fence_sentence(&tokens);
            let canonical = format!("ctx {sentence}");
            return Ok(Parsed { command: AgentCommand::Fence { sentence }, format, canonical });
        }
        let w = words(&tokens);
        let (command, canonical) = sentence(&tokens, &w)?;
        Ok(Parsed { command, format, canonical })
    }))
}

/// The words as they'd be typed at a shell for ctx-fence (`make agent named "b"` is its
/// `make agent "b"`).
fn fence_sentence(tokens: &[Token]) -> String {
    let named = |i: usize| i == 2 && tokens[i].text.eq_ignore_ascii_case("named");
    let tokens: Vec<&Token> = (0..tokens.len()).filter(|i| !named(*i)).map(|i| &tokens[i]).collect();
    let plain = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./~".contains(c));
    let shown = tokens.iter().enumerate().map(|(i, t)| {
        let named =
            i > 0 && matches!(tokens[i - 1].text.as_str(), "agent" | "service" | "person" | "space" | "project");
        if named || !plain(&t.text) { quote(&t.text) } else { t.text.clone() }
    });
    shown.collect::<Vec<_>>().join(" ")
}

fn sentence(t: &[Token], w: &[String]) -> Result<(AgentCommand, String), ParseError> {
    let s = |i: usize| w.get(i).map(String::as_str);
    if s(0) == Some("set") {
        let name = name_at(t, 3, "agent", "ctx set up agent \"email-agent\"")?;
        no_more(t, 4)?;
        let c = format!("ctx set up agent {}", quote(&name));
        return Ok((AgentCommand::SetUp { name }, c));
    }
    // switch to agent "b" | switch tab 5 to agent "b"
    let (tab, at) = match (s(1), s(2)) {
        (Some("tab"), Some(n)) => match n.parse::<u64>() {
            Ok(n) => (Some(n), 3),
            Err(_) => return Err(ParseError::new("Which tab? `ctx switch tab 5 to agent \"<name>\"`.")),
        },
        _ => (None, 1),
    };
    if s(at) != Some("to") || s(at + 1) != Some("agent") {
        return Err(ParseError::new("Switch to whom? `ctx switch to agent \"<name>\"`."));
    }
    let name = name_at(t, at + 2, "agent", "ctx switch to agent \"email-agent\"")?;
    no_more(t, at + 3)?;
    let c = match tab {
        Some(n) => format!("ctx switch tab {n} to agent {}", quote(&name)),
        None => format!("ctx switch to agent {}", quote(&name)),
    };
    Ok((AgentCommand::Switch { name, tab }, c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::Token;

    fn tokens(s: &str) -> Vec<Token> {
        crate::parse::split_for_tests(s).into_iter().map(|text| Token { text }).collect()
    }

    fn p(s: &str) -> Result<Parsed, ParseError> {
        parse(&tokens(s)).expect("an agent sentence")
    }

    #[test]
    fn every_example_parses_and_its_canonical_form_parses_the_same() {
        for (s, _) in EXAMPLES {
            let a = p(s.trim_start_matches("ctx ")).unwrap_or_else(|e| panic!("{s}: {}", e.message));
            let b =
                p(a.canonical.trim_start_matches("ctx ")).unwrap_or_else(|e| panic!("{}: {}", a.canonical, e.message));
            assert_eq!(a.command, b.command, "{s}");
            assert_eq!(a.canonical, b.canonical, "{s}");
        }
    }

    #[test]
    fn forms() {
        assert_eq!(p("set up agent b").unwrap().command, AgentCommand::SetUp { name: "b".into() });
        assert_eq!(p("switch to agent b").unwrap().command, AgentCommand::Switch { name: "b".into(), tab: None });
        assert_eq!(
            p("switch tab 5 to agent b as json").unwrap().command,
            AgentCommand::Switch { name: "b".into(), tab: Some(5) }
        );
        assert!(p("set up agent").is_err());
        assert!(p("switch agent b").is_err());
        assert!(p("switch to agent b now").is_err());
    }

    #[test]
    fn accounts_are_ctx_fences() {
        for (s, fence) in [
            ("make agent named b", "make agent \"b\""),
            ("allow agent a to read \"~/My notes\"", "allow agent \"a\" to read \"~/My notes\""),
            ("lock agent b", "lock agent \"b\""),
            ("list spaces", "list spaces"),
        ] {
            assert_eq!(p(s).unwrap().command, AgentCommand::Fence { sentence: fence.into() }, "{s}");
        }
        // Not ours: the main grammar's sentences.
        assert!(parse(&tokens("make launcher named x for /bin/ls at ~")).is_none());
        assert!(parse(&tokens("remove hooks for claude")).is_none());
        assert!(parse(&tokens("show tab 4")).is_none());
    }
}
