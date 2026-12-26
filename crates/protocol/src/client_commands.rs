//! Client-side colon command specifications shared by the TUI and the Web
//! Console. This table is the single source for command names, aliases,
//! usage, and descriptions; argument parsing and execution stay with each
//! client. The TypeScript bindings emit this table verbatim.

use serde::Serialize;

/// Client surface offering a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientSurface {
    Tui,
    Web,
}

/// One colon command offered by a client surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClientCommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Usage without the leading colon (e.g. `model [ref]`).
    pub usage: &'static str,
    pub description: &'static str,
    pub surfaces: &'static [ClientSurface],
}

use ClientSurface::{Tui, Web};

/// All client commands, in display order.
pub const CLIENT_COMMANDS: &[ClientCommandSpec] = &[
    ClientCommandSpec {
        name: "help",
        aliases: &["?"],
        usage: "help [command]",
        description: "Show available commands or details for one command.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "noop",
        aliases: &["nop"],
        usage: "noop",
        description: "Validate command dispatch without side effects.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "compact",
        aliases: &[],
        usage: "compact",
        description: "Request immediate Worker context compaction.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "rewind",
        aliases: &["rollback"],
        usage: "rewind",
        description: "Select a past user input to rewind to.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "peer",
        aliases: &[],
        usage: "peer <worker-name>",
        description: "Register another existing Worker as a reciprocal metadata peer.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "model",
        aliases: &[],
        usage: "model [ref]",
        description: "Show current/pending model and Runtime choices, or select for the next run boundary.",
        surfaces: &[Tui],
    },
    ClientCommandSpec {
        name: "config",
        aliases: &[],
        usage: "config [show [key] | set <key> <value>]",
        description: "List, show, or set typed Worker settings by key.",
        surfaces: &[Tui, Web],
    },
    ClientCommandSpec {
        name: "notify",
        aliases: &[],
        usage: "notify <message>",
        description: "Send an agent-visible notification to the Worker.",
        surfaces: &[Web],
    },
];

/// Commands offered on one client surface, in display order.
pub fn client_commands_for(
    surface: ClientSurface,
) -> impl Iterator<Item = &'static ClientCommandSpec> {
    CLIENT_COMMANDS
        .iter()
        .filter(move |spec| spec.surfaces.contains(&surface))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_and_aliases_are_unique_across_surfaces() {
        let mut seen = HashSet::new();
        for spec in CLIENT_COMMANDS {
            assert!(seen.insert(spec.name), "duplicate command {}", spec.name);
            for alias in spec.aliases {
                assert!(seen.insert(*alias), "duplicate alias {alias}");
            }
            assert!(!spec.surfaces.is_empty(), "{} has no surface", spec.name);
            assert!(spec.usage.starts_with(spec.name), "{} usage", spec.name);
        }
    }

    #[test]
    fn surface_lists_match_client_offerings() {
        let tui: Vec<&str> = client_commands_for(ClientSurface::Tui)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            tui,
            [
                "help", "noop", "compact", "rewind", "peer", "model", "config"
            ]
        );
        let web: Vec<&str> = client_commands_for(ClientSurface::Web)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            web,
            [
                "help", "noop", "compact", "rewind", "peer", "config", "notify"
            ]
        );
    }
}
