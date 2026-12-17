//! `hive relay` (hidden): the ssh side of `hive ask <project>@<remote>`. The logic, and
//! why it is built this way, is in `common/relay.rs`.

use anyhow::Result;

use crate::cli::RelayCommand;
use crate::common::relay;

pub fn run(command: RelayCommand) -> Result<()> {
    match command {
        RelayCommand::Hello { project } => {
            println!(
                "{}",
                serde_json::to_string(&relay::hello(project.as_deref()))?
            );
        }
        RelayCommand::Feed { manager, after } => {
            println!("{}", serde_json::to_string(&relay::feed(&manager, after)?)?);
        }
        RelayCommand::Post => {
            let mut input = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
            let posted = relay::post(&input)?;
            println!("{}", serde_json::to_string(&relay::PostAnswer { posted })?);
        }
        RelayCommand::Pull { remote, manager } => relay::run_pull(&remote, &manager)?,
    }
    Ok(())
}
