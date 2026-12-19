//! Slash commands over ACP. Clients only offer what the agent advertised, and
//! send a pick back as plain prompt text, so the names here are exactly what
//! the TUI palette accepts after the `/`.

use std::collections::HashSet;
use std::fmt;
use std::iter;
use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, SessionUpdate,
    UnstructuredCommandInput,
};
use futures::future::BoxFuture;
use maki_agent::command::{
    COMMAND_PREFIX, COMPACT_DESCRIPTION, COMPACT_NAME, CommandOutput, CustomCommand, PromptCommand,
    skill_slash_names,
};
use maki_agent::{McpPromptInfo, McpPromptRef, McpSkillInfo};
use maki_storage::id::MakiId;
use tokio::sync::watch;

const COMPACT_HINT: &str = "optional guidance";
const CUSTOM_ARGS_HINT: &str = "arguments";

pub struct HostCommand {
    pub name: Arc<str>,
    pub description: Arc<str>,
    pub max_args: usize,
    pub plugin: Option<Arc<str>>,
}

#[derive(Debug, PartialEq)]
pub struct LuaCommand {
    pub plugin: Arc<str>,
    pub name: Arc<str>,
    pub args: String,
}

pub trait CommandHost: Send + Sync {
    fn commands(&self) -> Vec<HostCommand>;
    fn subscribe(&self) -> watch::Receiver<()>;
    fn run(
        &self,
        session: MakiId,
        command: LuaCommand,
    ) -> BoxFuture<'static, Result<CommandOutput, String>>;
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    Lua(LuaCommand),
    Compact { instructions: Option<String> },
    Prompt { message: String },
    McpPrompt(McpPromptRef),
}

enum Command<'a> {
    Compact,
    Host(&'a HostCommand),
    Prompt(PromptCommand<'a>),
    Skill {
        name: String,
        skill: &'a McpSkillInfo,
    },
}

impl Command<'_> {
    fn is_named(&self, typed: &str) -> bool {
        match self {
            Self::Compact => COMPACT_NAME.eq_ignore_ascii_case(typed),
            Self::Host(cmd) => cmd.name[1..].eq_ignore_ascii_case(typed),
            Self::Prompt(command) => command.is_named(typed),
            Self::Skill { name, .. } => name.eq_ignore_ascii_case(typed),
        }
    }

    fn takes_args(&self) -> bool {
        match self {
            Self::Compact => true,
            Self::Host(cmd) => cmd.max_args > 0,
            Self::Prompt(command) => command.takes_args(),
            Self::Skill { .. } => true,
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Compact => COMPACT_DESCRIPTION,
            Self::Host(cmd) => &cmd.description,
            Self::Prompt(command) => command.description(),
            Self::Skill { skill, .. } => &skill.description,
        }
    }

    fn hint(&self) -> String {
        match self {
            Self::Compact => COMPACT_HINT.to_owned(),
            Self::Prompt(PromptCommand::Custom(cmd)) => cmd
                .argument_hint
                .as_deref()
                .unwrap_or(CUSTOM_ARGS_HINT)
                .to_owned(),
            Self::Prompt(PromptCommand::Mcp(prompt)) => mcp_hint(prompt),
            Self::Host(_) | Self::Skill { .. } => CUSTOM_ARGS_HINT.to_owned(),
        }
    }
}

impl fmt::Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compact => f.write_str(COMPACT_NAME),
            Self::Host(cmd) => f.write_str(&cmd.name[1..]),
            Self::Prompt(command) => write!(f, "{command}"),
            Self::Skill { name, .. } => f.write_str(name),
        }
    }
}

fn mcp_hint(prompt: &McpPromptInfo) -> String {
    let mut hint = String::new();
    for arg in &prompt.arguments {
        if !hint.is_empty() {
            hint.push(' ');
        }
        let (open, close) = if arg.required { ('<', '>') } else { ('[', ']') };
        hint.push(open);
        hint.push_str(&arg.name);
        hint.push(close);
    }
    hint
}

fn commands<'a>(
    custom: &'a [CustomCommand],
    prompts: &'a [McpPromptInfo],
    skills: &'a [McpSkillInfo],
    host: &'a [HostCommand],
) -> impl Iterator<Item = Command<'a>> {
    let hosted = host.iter().filter(|cmd| {
        cmd.name.starts_with(COMMAND_PREFIX)
            && cmd.name.len() > 1
            && !cmd.name.contains(char::is_whitespace)
    });
    let reserved = iter::once("/compact").chain(hosted.clone().map(|cmd| cmd.name.as_ref()));
    let names = skill_slash_names(custom, prompts, skills, reserved);
    iter::once(Command::Compact)
        .chain(
            hosted
                .clone()
                .filter(|cmd| cmd.plugin.is_none())
                .map(Command::Host),
        )
        .chain(PromptCommand::catalog(custom, prompts).map(|(_, command)| Command::Prompt(command)))
        .chain(hosted.filter(|cmd| cmd.plugin.is_some()).map(Command::Host))
        .chain(names.into_iter().map(|(i, name)| Command::Skill {
            name: name[1..].to_owned(),
            skill: &skills[i],
        }))
}

/// The full list, since each update replaces whatever the client had. A name
/// that matches an earlier one case-blind is left out, as [`parse`] could
/// never reach it.
pub fn available_commands(
    custom: &[CustomCommand],
    prompts: &[McpPromptInfo],
    skills: &[McpSkillInfo],
    host: &[HostCommand],
) -> SessionUpdate {
    let mut available = Vec::new();
    let mut seen = HashSet::new();
    for command in commands(custom, prompts, skills, host) {
        let name = command.to_string();
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let input = command.takes_args().then(|| {
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(command.hint()))
        });
        available.push(AvailableCommand::new(name, command.description()).input(input));
    }
    SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(available))
}

/// {text} is the prompt's first block when that block is text: a command has
/// to lead the prompt. The server attaches every later block (resource links,
/// embedded resources, images, more text) to the resulting message as it does
/// for a plain prompt. [`Invocation::Compact`] has no message, so it drops them.
///
/// `Ok(None)` hands the prompt to the model unchanged: no leading `/`, a name
/// nothing registered (`/usr/bin ...`), or arguments for a command that takes
/// none (like the TUI, which then sends the line as text). Names match
/// case-blind and arguments arrive trimmed. Zed only sends advertised names in
/// their exact case; the case-blind match serves other clients.
///
/// `Err` is a known command it cannot run, such as an MCP prompt missing a
/// required argument. The server answers with the message as an
/// `agent_message_chunk`, ends the prompt with `end_turn`, and adds nothing to
/// the history.
pub fn parse(
    text: &str,
    custom: &[CustomCommand],
    prompts: &[McpPromptInfo],
    skills: &[McpSkillInfo],
    host: &[HostCommand],
) -> Result<Option<Invocation>, String> {
    let Some(line) = text.trim().strip_prefix(COMMAND_PREFIX) else {
        return Ok(None);
    };
    let (name, args) = line
        .split_once(char::is_whitespace)
        .map_or((line, ""), |(name, args)| (name, args.trim()));
    let Some(command) =
        commands(custom, prompts, skills, host).find(|command| command.is_named(name))
    else {
        return Ok(None);
    };
    if !args.is_empty() && !command.takes_args() {
        return Ok(None);
    }
    Ok(Some(match command {
        Command::Compact => Invocation::Compact {
            instructions: (!args.is_empty()).then(|| args.to_owned()),
        },
        Command::Host(cmd) => {
            if args.split_whitespace().count() > cmd.max_args {
                return Ok(None);
            }
            let Some(plugin) = &cmd.plugin else {
                return Err(format!("{} needs the Maki terminal.", cmd.name));
            };
            Invocation::Lua(LuaCommand {
                plugin: Arc::clone(plugin),
                name: Arc::clone(&cmd.name),
                args: args.to_owned(),
            })
        }
        Command::Prompt(PromptCommand::Custom(cmd)) => Invocation::Prompt {
            message: cmd.render(args),
        },
        Command::Prompt(PromptCommand::Mcp(prompt)) => Invocation::McpPrompt(prompt.resolve(args)?),
        Command::Skill { skill, .. } => Invocation::McpPrompt(McpPromptRef::for_skill(
            skill.server.clone(),
            skill.uri.clone(),
        )),
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use maki_agent::command::{APPENDED_ARGUMENTS_LABEL, CommandScope};
    use maki_agent::mcp::USAGE_PREFIX;
    use test_case::test_case;

    use super::*;

    const REVIEW: &str = "review";
    const REVIEW_HINT: &str = "<file>";
    const REVIEW_CONTENT: &str = "Review $ARGUMENTS";
    const REVIEW_DESCRIPTION: &str = "Code review";
    const FIX: &str = "fix";
    const FIX_CONTENT: &str = "Fix the code";
    const NOTES: &str = "notes";
    const NOTES_CONTENT: &str = "Notes on $ARGUMENTS";
    const TODO: &str = "todo";
    const TODO_HINT: &str = "<topic>";
    const TODO_CONTENT: &str = "List the open todos";
    const GREET: &str = "srv:greet";
    const GREET_QUALIFIED: &str = "srv.greet";
    const GREET_HINT: &str = "<name> [tone]";
    const GREET_DESCRIPTION: &str = "Say hello";
    const PING: &str = "srv:ping";
    const PING_QUALIFIED: &str = "srv.ping";
    const SPACED: &str = "srv:say hi";
    const SPACED_QUALIFIED: &str = "srv.say hi";
    const COLLIDING_PROMPT: &str = "USER:fix";
    const COLLIDING_QUALIFIED: &str = "user.fix";
    const NAME_ARG: &str = "name";
    const TONE_ARG: &str = "tone";
    const PROJECT_REVIEW: &str = "project:review";
    const USER_FIX: &str = "user:fix";
    const USER_NOTES: &str = "user:notes";
    const USER_TODO: &str = "user:todo";
    const SRC_MAIN: &str = "src/main.rs";
    const REVIEW_SRC_MAIN: &str = "Review src/main.rs";
    const GUIDANCE: &str = "keep the test plan";

    fn custom_command(
        name: &str,
        scope: CommandScope,
        content: &str,
        hint: Option<&str>,
        accepts_args: bool,
    ) -> CustomCommand {
        CustomCommand {
            name: name.into(),
            description: String::new(),
            content: content.into(),
            scope,
            accepts_args,
            argument_hint: hint.map(Into::into),
        }
    }

    fn sample_custom() -> Vec<CustomCommand> {
        let review = CustomCommand {
            description: REVIEW_DESCRIPTION.into(),
            ..custom_command(
                REVIEW,
                CommandScope::Project,
                REVIEW_CONTENT,
                Some(REVIEW_HINT),
                true,
            )
        };
        vec![
            review,
            custom_command(FIX, CommandScope::User, FIX_CONTENT, None, false),
            custom_command(NOTES, CommandScope::User, NOTES_CONTENT, None, true),
            custom_command(
                TODO,
                CommandScope::User,
                TODO_CONTENT,
                Some(TODO_HINT),
                true,
            ),
        ]
    }

    fn sample_prompts() -> Vec<McpPromptInfo> {
        let greet = McpPromptInfo {
            description: GREET_DESCRIPTION.into(),
            ..McpPromptInfo::new(
                GREET,
                GREET_QUALIFIED,
                &[(NAME_ARG, true), (TONE_ARG, false)],
            )
        };
        vec![
            greet,
            McpPromptInfo::new(PING, PING_QUALIFIED, &[]),
            McpPromptInfo::new(SPACED, SPACED_QUALIFIED, &[]),
        ]
    }

    fn advertised_in(custom: &[CustomCommand], prompts: &[McpPromptInfo]) -> Vec<AvailableCommand> {
        let SessionUpdate::AvailableCommandsUpdate(update) =
            available_commands(custom, prompts, &[], &[])
        else {
            panic!("expected an available commands update");
        };
        update.available_commands
    }

    fn advertised(name: &str) -> AvailableCommand {
        advertised_in(&sample_custom(), &sample_prompts())
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
    }

    fn run(text: &str) -> Result<Option<Invocation>, String> {
        parse(text, &sample_custom(), &sample_prompts(), &[], &[])
    }

    fn prompt_ref(qualified_name: &str, arguments: &[(&str, &str)]) -> McpPromptRef {
        McpPromptRef {
            qualified_name: qualified_name.into(),
            arguments: arguments
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn advertises_every_typable_command_without_slash() {
        let names: Vec<_> = advertised_in(&sample_custom(), &sample_prompts())
            .into_iter()
            .map(|c| c.name)
            .collect();
        let expected = [
            COMPACT_NAME,
            PROJECT_REVIEW,
            USER_FIX,
            USER_NOTES,
            USER_TODO,
            GREET,
            PING,
        ];
        assert_eq!(names, expected);
    }

    #[test]
    fn case_blind_collision_keeps_the_first() {
        let custom = [custom_command(
            FIX,
            CommandScope::User,
            FIX_CONTENT,
            None,
            false,
        )];
        let prompts = [McpPromptInfo::new(
            COLLIDING_PROMPT,
            COLLIDING_QUALIFIED,
            &[],
        )];
        let names: Vec<_> = advertised_in(&custom, &prompts)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, [COMPACT_NAME, USER_FIX]);
        assert_eq!(
            parse(&format!("/{COLLIDING_PROMPT}"), &custom, &prompts, &[], &[]),
            Ok(Some(Invocation::Prompt {
                message: FIX_CONTENT.into()
            }))
        );
    }

    #[test]
    fn host_commands_reserve_skill_names_and_dispatch_exactly_as_listed() {
        let plugin: Arc<str> = "shortcuts".into();
        let command = |name: &str, plugin| HostCommand {
            name: name.into(),
            description: name.into(),
            max_args: 1,
            plugin,
        };
        let host = [
            command("/Deploy", Some(plugin.clone())),
            command("/theme", None),
            command("/THEME", Some(plugin.clone())),
            command("/compact", Some(plugin.clone())),
            command("/project:review", Some(plugin.clone())),
            command("/not typable", Some(plugin.clone())),
        ];
        let skills = [McpSkillInfo {
            server: "hub".into(),
            name: "deploy".into(),
            description: "MCP skill".into(),
            uri: "skill://hub/deploy/SKILL.md".into(),
            files: vec![],
            dynamic: false,
        }];
        let custom = sample_custom();
        let SessionUpdate::AvailableCommandsUpdate(update) =
            available_commands(&custom, &[], &skills, &host)
        else {
            panic!("expected available commands")
        };
        let names: Vec<_> = update
            .available_commands
            .iter()
            .map(|cmd| cmd.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                COMPACT_NAME,
                "theme",
                PROJECT_REVIEW,
                USER_FIX,
                USER_NOTES,
                USER_TODO,
                "Deploy",
                "hub:deploy"
            ]
        );
        let run = |line| parse(line, &custom, &[], &skills, &host);
        assert_eq!(
            run("/deploy staging"),
            Ok(Some(Invocation::Lua(LuaCommand {
                plugin,
                name: "/Deploy".into(),
                args: "staging".into(),
            })))
        );
        assert!(matches!(
            run("/hub:deploy"),
            Ok(Some(Invocation::McpPrompt(_)))
        ));
        assert_eq!(run("/deploy two words"), Ok(None));
        assert!(run("/THEME").unwrap_err().contains("Maki terminal"));
        assert!(matches!(
            run("/project:review"),
            Ok(Some(Invocation::Prompt { .. }))
        ));
    }

    #[test]
    fn advertises_and_parses_mcp_skills() {
        let skills = [
            McpSkillInfo {
                server: "mcphub".into(),
                name: "deploy".into(),
                description: "Deploy workflow".into(),
                uri: "skill://mcphub/1/deploy/SKILL.md".into(),
                files: vec![],
                dynamic: false,
            },
            McpSkillInfo {
                server: "mcphub".into(),
                name: "compact".into(),
                description: "Collides with compact".into(),
                uri: "skill://mcphub/2/compact/SKILL.md".into(),
                files: vec![],
                dynamic: false,
            },
        ];
        let SessionUpdate::AvailableCommandsUpdate(update) =
            available_commands(&[], &[], &skills, &[])
        else {
            panic!("expected available commands");
        };
        let names: Vec<_> = update
            .available_commands
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, [COMPACT_NAME, "deploy", "mcphub:compact"]);
        assert_eq!(
            parse("/deploy staging", &[], &[], &skills, &[]),
            Ok(Some(Invocation::McpPrompt(McpPromptRef::for_skill(
                "mcphub".into(),
                "skill://mcphub/1/deploy/SKILL.md".into(),
            ))))
        );
        assert_eq!(
            parse("/mcphub:compact", &[], &[], &skills, &[]),
            Ok(Some(Invocation::McpPrompt(McpPromptRef::for_skill(
                "mcphub".into(),
                "skill://mcphub/2/compact/SKILL.md".into(),
            ))))
        );
    }

    #[test_case(COMPACT_NAME, Some(COMPACT_HINT) ; "compact_takes_guidance")]
    #[test_case(PROJECT_REVIEW, Some(REVIEW_HINT) ; "custom_hint_from_frontmatter")]
    #[test_case(USER_NOTES, Some(CUSTOM_ARGS_HINT) ; "custom_placeholder_without_hint")]
    #[test_case(USER_FIX, None ; "custom_without_args")]
    #[test_case(GREET, Some(GREET_HINT) ; "mcp_prompt_args")]
    #[test_case(PING, None ; "mcp_prompt_without_args")]
    fn advertised_hint(name: &str, expected: Option<&str>) {
        let hint = advertised(name).input.map(|input| match input {
            AvailableCommandInput::Unstructured(unstructured) => unstructured.hint,
            _ => panic!("expected unstructured input"),
        });
        assert_eq!(hint.as_deref(), expected);
    }

    #[test_case(PROJECT_REVIEW, REVIEW_DESCRIPTION ; "custom_own_description")]
    #[test_case(USER_FIX, FIX_CONTENT ; "custom_falls_back_to_body")]
    #[test_case(GREET, GREET_DESCRIPTION ; "mcp_own_description")]
    #[test_case(PING, PING ; "mcp_falls_back_to_name")]
    fn advertised_description(name: &str, expected: &str) {
        assert_eq!(advertised(name).description, expected);
    }

    #[test_case("/compact", None ; "no_guidance")]
    #[test_case("  /COMPACT \n", None ; "case_and_whitespace")]
    #[test_case("/compact   keep the test plan  ", Some(GUIDANCE) ; "guidance_trimmed")]
    #[test_case("/compact\tkeep the test plan", Some(GUIDANCE) ; "tab_separator")]
    #[test_case("/compact\u{3000}keep the test plan", Some(GUIDANCE) ; "unicode_separator")]
    #[test_case("/compact\nkeep it\nshort", Some("keep it\nshort") ; "multiline_guidance")]
    fn parses_compact(text: &str, expected: Option<&str>) {
        let instructions = expected.map(Into::into);
        assert_eq!(run(text), Ok(Some(Invocation::Compact { instructions })));
    }

    #[test_case("/project:review src/main.rs", REVIEW_SRC_MAIN ; "renders_args")]
    #[test_case(" /Project:REVIEW \t src/main.rs ", REVIEW_SRC_MAIN ; "case_and_whitespace")]
    #[test_case("/project:review", "Review " ; "args_optional")]
    #[test_case("/user:fix", FIX_CONTENT ; "no_args")]
    #[test_case("/user:todo", TODO_CONTENT ; "hint_without_placeholder_no_args")]
    fn parses_custom_command(text: &str, expected: &str) {
        let message = expected.into();
        assert_eq!(run(text), Ok(Some(Invocation::Prompt { message })));
    }

    #[test]
    fn custom_command_without_placeholder_appends_args() {
        let message = format!("{TODO_CONTENT}\n\n{APPENDED_ARGUMENTS_LABEL} {SRC_MAIN}");
        assert_eq!(
            run(&format!("/{USER_TODO} {SRC_MAIN}")),
            Ok(Some(Invocation::Prompt { message }))
        );
    }

    #[test_case("/srv:greet bob", &[(NAME_ARG, "bob")] ; "required_only")]
    #[test_case("/SRV:Greet  bob  very formal ", &[(NAME_ARG, "bob"), (TONE_ARG, "very formal")] ; "last_takes_rest")]
    fn parses_mcp_prompt(text: &str, arguments: &[(&str, &str)]) {
        let expected = Invocation::McpPrompt(prompt_ref(GREET_QUALIFIED, arguments));
        assert_eq!(run(text), Ok(Some(expected)));
    }

    #[test]
    fn mcp_prompt_missing_required_arg_is_rejected() {
        assert_eq!(
            run(&format!("/{GREET}")).unwrap_err(),
            format!("{USAGE_PREFIX} /{GREET} <{NAME_ARG}>")
        );
    }

    #[test_case("/usr/bin is broken" ; "absolute_path")]
    #[test_case("/unknowncmd" ; "unknown_command")]
    #[test_case("/comp" ; "prefix_is_not_fuzzy")]
    #[test_case("/compact!" ; "bang")]
    #[test_case("/ compact" ; "space_after_slash")]
    #[test_case("/" ; "bare_slash")]
    #[test_case("" ; "empty")]
    #[test_case("compact" ; "no_slash")]
    #[test_case("please /compact" ; "slash_mid_text")]
    #[test_case("/user:fix now" ; "args_for_custom_without_args")]
    #[test_case("/user:fix\nand the docs too" ; "body_after_custom_without_args")]
    #[test_case("/srv:ping now" ; "args_for_prompt_without_args")]
    #[test_case("/srv:say hi" ; "untypable_prompt")]
    fn passes_through(text: &str) {
        assert_eq!(run(text), Ok(None));
    }
}
