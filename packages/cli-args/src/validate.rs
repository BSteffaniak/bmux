//! Checks that a command tree's declarations are consistent.

use crate::command::Command;

impl Command {
    /// Every inconsistent declaration in this tree, one line each: two
    /// arguments of a command (counting inherited global options and the
    /// generated help and version flags) with the same id, long or short
    /// flag; two subcommands answering to the same name; and conflicts or
    /// requirements naming an argument the command does not have.
    ///
    /// Parsing still works with such a tree: the first declaration wins.
    #[must_use]
    pub fn declaration_clashes(mut self) -> Vec<String> {
        if self.bin_name.is_none() {
            self.bin_name = Some(self.name.to_string());
        }
        let mut clashes = Vec::new();
        self.collect_clashes(&mut clashes);
        clashes
    }

    fn collect_clashes(&mut self, clashes: &mut Vec<String>) {
        self.prepare();
        let path = self.usage_name().to_owned();
        let args = &self.args;
        for (index, arg) in args.iter().enumerate() {
            for earlier in &args[..index] {
                if earlier.id == arg.id {
                    clashes.push(format!("{path}: id '{}' is declared twice", arg.id));
                }
                if let (Some(long), Some(other)) = (&arg.long, &earlier.long)
                    && long == other
                {
                    clashes.push(format!(
                        "{path}: --{long} is declared by both '{}' and '{}'",
                        earlier.id, arg.id
                    ));
                }
                if let (Some(short), Some(other)) = (arg.short, earlier.short)
                    && short == other
                {
                    clashes.push(format!(
                        "{path}: -{short} is declared by both '{}' and '{}'",
                        earlier.id, arg.id
                    ));
                }
            }
            for named in arg.conflicts.iter().chain(&arg.requires) {
                if self.find_arg(named).is_none() {
                    clashes.push(format!(
                        "{path}: '{}' names unknown argument '{named}'",
                        arg.id
                    ));
                }
            }
        }
        let mut names: Vec<&str> = Vec::new();
        for sub in &self.subcommands {
            for name in std::iter::once(&sub.name).chain(&sub.aliases) {
                if names.contains(&name.as_ref()) {
                    clashes.push(format!(
                        "{path}: subcommand name '{name}' is declared twice"
                    ));
                } else {
                    names.push(name);
                }
            }
        }
        for sub in &mut self.subcommands {
            sub.collect_clashes(clashes);
        }
    }
}
