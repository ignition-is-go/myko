//! Test only. The rows below a project, in a package apart from the one of
//! the project, as the types of a service are. Both programs link it.

mod note {
    use myko::prelude::*;
    use two_servers_types::{ConnectProject, ConnectProjectId};

    /// A row under a project that both programs know.
    #[myko_item(shared(below = project_id))]
    pub struct ConnectNote {
        #[belongs_to(ConnectProject)]
        pub project_id: ConnectProjectId,
        pub text: String,
    }
}

mod file {
    use myko::prelude::*;
    use two_servers_types::ConnectProjectId;

    /// A row that can sit below a project and is not removed with it. One
    /// that names no project stays at the server that made it.
    #[myko_item(shared(below = project_id))]
    pub struct ConnectFile {
        pub project_id: Option<ConnectProjectId>,
        pub name: String,
    }
}

mod secret {
    use myko::prelude::*;

    /// A row that never leaves the server.
    #[myko_item(local)]
    pub struct ConnectSecret {
        pub text: String,
    }
}

mod commands {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };
    use two_servers_types::ConnectProjectId;

    use super::{file::ConnectFile, note::ConnectNote, secret::ConnectSecret};

    /// Writes several notes and a file under a project, and one row that
    /// stays at this server, as one command.
    #[myko_command]
    pub struct WriteConnectNotes {
        pub project_id: ConnectProjectId,
        pub notes: Vec<String>,
        pub text: String,
        /// The id of the file below the project. None is written without it.
        pub file: Option<String>,
        /// The id of the row that stays here. None is written without it.
        pub secret: Option<String>,
        /// How long the command rests after the notes, in milliseconds, so
        /// that a commit of the store falls between its writes.
        pub pause_ms: Option<u64>,
    }

    impl CommandHandler for WriteConnectNotes {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for id in &self.notes {
                ctx.emit_set(&ConnectNote {
                    id: id.as_str().into(),
                    project_id: self.project_id.clone(),
                    text: self.text.clone(),
                })?;
            }
            if let Some(millis) = self.pause_ms {
                std::thread::sleep(std::time::Duration::from_millis(millis));
            }
            if let Some(id) = &self.file {
                ctx.emit_set(&ConnectFile {
                    id: id.as_str().into(),
                    project_id: Some(self.project_id.clone()),
                    name: self.text.clone(),
                })?;
            }
            if let Some(id) = &self.secret {
                ctx.emit_set(&ConnectSecret {
                    id: id.as_str().into(),
                    text: self.text.clone(),
                })?;
            }
            Ok(())
        }
    }
}

pub use commands::*;
pub use file::*;
pub use note::*;
pub use secret::*;
