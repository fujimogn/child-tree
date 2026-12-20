//! Exercise the std and Tokio APIs in one binary for code size comparisons.

use std::{env, io, process::Command, thread, time::Duration};

use child_tree::tokio as async_tree;
use tokio::process::Command as AsyncCommand;

fn worker() -> io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command.arg("--worker");
    Ok(command)
}

fn std_tree() -> io::Result<()> {
    let (mut child, mut tree) = child_tree::spawn(&mut worker()?)?;
    let _ = tree.wait_timeout(&mut child, Duration::ZERO)?;
    tree.stop(&mut child, Duration::ZERO)?;

    let (mut child, tree) = child_tree::spawn(&mut worker()?)?;
    tree.close(&mut child)?;

    let (mut child, tree) = child_tree::spawn(&mut worker()?)?;
    tree.detach()?;
    child.kill()?;
    child.wait()?;
    Ok(())
}

async fn tokio_tree() -> io::Result<()> {
    let (mut child, mut tree) = async_tree::spawn(&mut AsyncCommand::from(worker()?))?;
    let _ = tree.wait_timeout(&mut child, Duration::ZERO).await?;
    tree.stop(&mut child, Duration::ZERO).await?;

    let (mut child, tree) = async_tree::spawn(&mut AsyncCommand::from(worker()?))?;
    tree.close(&mut child).await?;

    let (mut child, tree) = async_tree::spawn(&mut AsyncCommand::from(worker()?))?;
    tree.detach()?;
    child.kill().await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    if env::args_os().nth(1).is_some_and(|arg| arg == "--worker") {
        thread::sleep(Duration::from_secs(30));
        return Ok(());
    }
    std_tree()?;
    tokio_tree().await
}
