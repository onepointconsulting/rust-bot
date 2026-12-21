//! Running a skill by typing `/<skill-name> [args]`, as Claude Code does.
//!
//! A skill invocation is not a command with its own reply: it starts a normal
//! agent turn. The typed text stays the user's message (so history, titles and
//! the UI stay readable) and the skill's instructions ride along as a
//! *skill block* appended after it. The session stores that block beside the
//! clean text and replays it byte for byte, like the runtime-context prefix.
//!
//! Everything here is pure string handling so it can be unit-tested without an
//! agent loop. Builtin commands win over skills: the caller must only look for
//! a skill after the [`CommandRouter`](super::router::CommandRouter) declined
//! the text.

use super::router::normalize_command_text;

/// Session-message key holding the skill block next to the clean typed text.
pub const SKILL_INVOCATION_KEY: &str = "skill_invocation";

/// Opening of every skill block; [`split_skill_invocation`] looks for it.
const SKILL_BLOCK_OPENING: &str = "[Skill Invocation: ";

/// Separator between the user's text and the skill block.
const SKILL_BLOCK_SEPARATOR: &str = "\n\n";

/// A skill the user asked to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInvocation {
    /// Canonical skill name, as listed by the skills loader.
    pub name: String,
    /// Everything typed after the command, trimmed; empty when there is none.
    pub args: String,
}

/// Recognise `/<skill-name> [args]` against the installed skills.
///
/// The text is normalised first (trimmed, `/cmd@bot` suffix stripped). The
/// skill name is matched case-insensitively and returned in its canonical
/// spelling. Returns `None` for plain text, a bare `/`, or a name that is not
/// an installed skill.
pub fn parse_skill_invocation(text: &str, skill_names: &[String]) -> Option<SkillInvocation> {
    let normalized = normalize_command_text(text);
    let command_line = normalized.strip_prefix('/')?;
    let (typed_name, args) = match command_line.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (command_line, ""),
    };
    if typed_name.is_empty() {
        return None;
    }
    let name = skill_names
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(typed_name))?;
    Some(SkillInvocation {
        name: name.clone(),
        args: args.to_string(),
    })
}

/// The skill block shown to the model: the tag line, the skill's instructions
/// (frontmatter already stripped by the caller) and, when given, the arguments.
pub fn build_skill_invocation_block(name: &str, instructions: &str, args: &str) -> String {
    let mut block = format!("{SKILL_BLOCK_OPENING}{name}]\n{}", instructions.trim());
    if !args.trim().is_empty() {
        block.push_str(&format!("\n\nArguments: {}", args.trim()));
    }
    block
}

/// Put `block` after the user's `text`, in the one format the model sees it in.
/// [`split_skill_invocation`] is the inverse.
pub fn append_skill_invocation(text: &str, block: &str) -> String {
    format!("{text}{SKILL_BLOCK_SEPARATOR}{block}")
}

/// Split content built by [`append_skill_invocation`] back into
/// `(user_text, skill_block)`, or `None` when it carries no skill block.
///
/// Joining the halves with [`append_skill_invocation`] reproduces the content
/// byte for byte.
pub fn split_skill_invocation(content: &str) -> Option<(&str, &str)> {
    let marker = format!("{SKILL_BLOCK_SEPARATOR}{SKILL_BLOCK_OPENING}");
    let split_at = content.find(&marker)?;
    Some((
        &content[..split_at],
        &content[split_at + SKILL_BLOCK_SEPARATOR.len()..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skills() -> Vec<String> {
        vec!["tdd".to_string(), "Code-Review".to_string()]
    }

    #[test]
    fn parses_a_bare_skill_name() {
        assert_eq!(
            parse_skill_invocation("/tdd", &skills()),
            Some(SkillInvocation {
                name: "tdd".into(),
                args: String::new()
            })
        );
    }

    #[test]
    fn parses_arguments_trimmed_and_kept_verbatim_inside() {
        let parsed = parse_skill_invocation("  /tdd  add   a parser ", &skills()).unwrap();
        assert_eq!(parsed.args, "add   a parser");
    }

    #[test]
    fn matches_case_insensitively_and_returns_canonical_name() {
        let parsed = parse_skill_invocation("/code-review main", &skills()).unwrap();
        assert_eq!(parsed.name, "Code-Review");
        assert_eq!(parsed.args, "main");
    }

    #[test]
    fn strips_a_telegram_bot_suffix() {
        let parsed = parse_skill_invocation("/tdd@MyBot go", &skills()).unwrap();
        assert_eq!(parsed.name, "tdd");
        assert_eq!(parsed.args, "go");
    }

    #[test]
    fn ignores_plain_text_unknown_names_and_a_bare_slash() {
        assert_eq!(parse_skill_invocation("tdd", &skills()), None);
        assert_eq!(parse_skill_invocation("/unknown", &skills()), None);
        assert_eq!(parse_skill_invocation("/", &skills()), None);
        assert_eq!(parse_skill_invocation("/tdd2", &skills()), None);
    }

    #[test]
    fn block_contains_name_instructions_and_arguments() {
        let block =
            build_skill_invocation_block("tdd", "  Write the test first.\n", " add parser ");
        assert_eq!(
            block,
            "[Skill Invocation: tdd]\nWrite the test first.\n\nArguments: add parser"
        );
    }

    #[test]
    fn block_omits_the_arguments_line_when_there_are_none() {
        let block = build_skill_invocation_block("tdd", "Body", "  ");
        assert_eq!(block, "[Skill Invocation: tdd]\nBody");
    }

    #[test]
    fn append_and_split_round_trip_byte_for_byte() {
        let block = build_skill_invocation_block("tdd", "Line one\n\nLine two", "x");
        let content = append_skill_invocation("/tdd x", &block);
        let (text, split_block) = split_skill_invocation(&content).unwrap();
        assert_eq!(text, "/tdd x");
        assert_eq!(split_block, block);
        assert_eq!(append_skill_invocation(text, split_block), content);
    }

    #[test]
    fn split_returns_none_without_a_skill_block() {
        assert_eq!(split_skill_invocation("just a message"), None);
        assert_eq!(split_skill_invocation("a\n\nb"), None);
    }
}
