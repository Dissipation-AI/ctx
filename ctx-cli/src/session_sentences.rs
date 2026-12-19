//! Sentences about agent sessions (SPEC.md § Sessions): listing them, showing and following one,
//! exporting it (blind, for review) and having a model review it. They share verbs with the main
//! grammar (`list`, `show`) but have their own shape, `<verb> session "<id>" …`, so they're read
//! here first and fall through to the main grammar otherwise.

use crate::agent_sentences::{name_at, no_more, take_format, words};
use crate::parse::{Format, ParseError, Token, quote, resolve_path};

#[derive(Clone, Debug, PartialEq)]
pub enum SessionCommand {
    List { harness: Option<String>, folder: Option<String>, limit: u32 },
    Show { session: String },
    Follow { session: String },
    Export { session: String, blind: bool },
    Review { session: String, model: Option<String> },
}

pub struct Parsed {
    pub command: SessionCommand,
    pub format: Format,
    pub canonical: String,
}

pub const EXAMPLES: &[(&str, &str)] = &[
    (
        "ctx list sessions by claude at ~/code/site up to 20",
        "Agent sessions from every harness (claude, antigravity, pi, codex, ctx-harness), newest first.",
    ),
    ("ctx show session \"4db0312f\"", "A session as text: the conversation, each tool call and some of its output."),
    ("ctx follow session \"4db0312f\"", "The same, printed as the session goes on (subagent tabs run this)."),
    (
        "ctx export session \"4db0312f\" blind",
        "The session in ctx's one format (JSON Lines); `blind` strips what tells which harness or model made it.",
    ),
    (
        "ctx review session \"4db0312f\" with \"gemini-3.8-flash\"",
        "A model reviews the blind session against a fixed rubric (the model from [review] in the config).",
    ),
];

/// A session sentence, or `None` when the words aren't one.
pub fn parse(tokens: &[Token], ctx: &crate::parse::Context) -> Option<Result<Parsed, ParseError>> {
    let w = words(tokens);
    let first = w.first()?.as_str();
    let second = w.get(1).map(String::as_str);
    let ours = match first {
        "list" => second == Some("sessions"),
        "show" | "follow" | "export" | "review" => second == Some("session"),
        _ => false,
    };
    if !ours {
        return None;
    }
    let mut tokens = tokens.to_vec();
    Some(take_format(&mut tokens).and_then(|format| {
        let w = words(&tokens);
        let (command, canonical) = sentence(&tokens, &w, ctx)?;
        Ok(Parsed { command, format, canonical })
    }))
}

fn sentence(t: &[Token], w: &[String], ctx: &crate::parse::Context) -> Result<(SessionCommand, String), ParseError> {
    let verb = w[0].as_str();
    if verb == "list" {
        let (mut harness, mut folder, mut limit) = (None, None, 30u32);
        let mut i = 2;
        while i < t.len() {
            match w[i].as_str() {
                "by" => {
                    harness = Some(name_at(t, i + 1, "harness", "ctx list sessions by claude")?.to_lowercase());
                    i += 2;
                }
                "at" => {
                    folder = Some(resolve_path(&name_at(t, i + 1, "folder", "ctx list sessions at ~/code/site")?, ctx));
                    i += 2;
                }
                "up" if w.get(i + 1).is_some_and(|x| x == "to") => {
                    let n = name_at(t, i + 2, "number", "ctx list sessions up to 50")?;
                    limit = n.parse().map_err(|_| ParseError::new(format!("`up to` takes a number, not \"{n}\".")))?;
                    i += 3;
                }
                other => {
                    return Err(ParseError::new(format!(
                        "I don't know what \"{other}\" means here. `ctx list sessions by claude at ~/code/site up to 20`"
                    )));
                }
            }
        }
        let mut c = "ctx list sessions".to_string();
        if let Some(h) = &harness {
            c.push_str(&format!(" by {h}"));
        }
        if let Some(f) = &folder {
            c.push_str(&format!(" at {}", quote(f)));
        }
        if limit != 30 {
            c.push_str(&format!(" up to {limit}"));
        }
        return Ok((SessionCommand::List { harness, folder, limit }, c));
    }
    let example = format!("ctx {verb} session \"4db0312f\"");
    let session = name_at(t, 2, "session", &example)?;
    let base = format!("ctx {verb} session {}", quote(&session));
    match verb {
        "show" => {
            no_more(t, 3)?;
            Ok((SessionCommand::Show { session }, base))
        }
        "follow" => {
            no_more(t, 3)?;
            Ok((SessionCommand::Follow { session }, base))
        }
        "export" => {
            let blind = w.get(3).is_some_and(|x| x == "blind");
            no_more(t, if blind { 4 } else { 3 })?;
            let c = if blind { format!("{base} blind") } else { base };
            Ok((SessionCommand::Export { session, blind }, c))
        }
        _ => {
            let model = if w.get(3).is_some_and(|x| x == "with") {
                let m = name_at(t, 4, "model", "ctx review session \"4db0312f\" with \"gemini-3.8-flash\"")?;
                no_more(t, 5)?;
                Some(m)
            } else {
                no_more(t, 3)?;
                None
            };
            let c = match &model {
                Some(m) => format!("{base} with {}", quote(m)),
                None => base,
            };
            Ok((SessionCommand::Review { session, model }, c))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::parse::{Command, Context, ParseError, Sentence, parse, split_for_tests};

    use super::SessionCommand;

    fn parse_sentence(s: &str, ctx: &Context) -> Result<Sentence, ParseError> {
        parse(&split_for_tests(s), ctx)
    }

    fn ctx() -> Context {
        Context { folder: "/w".into(), home: "/h".into(), now_ms: 0 }
    }

    fn cmd(s: &str) -> SessionCommand {
        match parse_sentence(s, &ctx()).unwrap().command {
            Command::Session(c) => c,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn session_sentences() {
        assert_eq!(cmd("list sessions"), SessionCommand::List { harness: None, folder: None, limit: 30 });
        assert_eq!(
            cmd("list sessions at ~/site by Claude up to 5"),
            SessionCommand::List { harness: Some("claude".into()), folder: Some("/h/site".into()), limit: 5 }
        );
        assert_eq!(cmd(r#"show session "4db0""#), SessionCommand::Show { session: "4db0".into() });
        assert_eq!(cmd("follow session abc"), SessionCommand::Follow { session: "abc".into() });
        assert_eq!(cmd("export session abc blind"), SessionCommand::Export { session: "abc".into(), blind: true });
        assert_eq!(
            cmd(r#"review session abc with "gemini-x""#),
            SessionCommand::Review { session: "abc".into(), model: Some("gemini-x".into()) }
        );
        assert!(parse_sentence("export session abc sideways", &ctx()).is_err());
        assert_eq!(parse_sentence("list sessions by pi as json", &ctx()).unwrap().canonical, "ctx list sessions by pi");
        // Other sentences with these verbs still belong to the main grammar.
        assert!(matches!(parse_sentence("list tabs", &ctx()).unwrap().command, Command::Server(_)));
        assert!(matches!(parse_sentence(r#"show "Dev server""#, &ctx()).unwrap().command, Command::Server(_)));
    }
}
