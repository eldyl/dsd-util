use crate::commands::DOCKER;
use crate::printer::{Color, color_println, color_println_fmt};
use anyhow::Context;
use chrono::{DateTime, Local, Utc};
use std::io::{BufRead, BufReader, IsTerminal, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// Determine if stdout is going to terminal
pub fn is_terminal() -> bool {
    std::io::stdout().is_terminal()
}

const TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

/// Gets the current time on the system in readable format
pub fn get_timestamp() -> String {
    Local::now().format(TIMESTAMP_FORMAT).to_string()
}

/// Splits a `docker logs --timestamps` line into a local, readable timestamp
/// and the message. Returns `None` if the line has no valid RFC 3339 prefix.
fn parse_docker_log_line(line: &str) -> Option<(String, &str)> {
    let (timestamp, message) = line.split_once(' ').unwrap_or((line, ""));
    let timestamp = DateTime::parse_from_rfc3339(timestamp).ok()?;

    Some((
        timestamp
            .with_timezone(&Local)
            .format(TIMESTAMP_FORMAT)
            .to_string(),
        message,
    ))
}

/// Formats a raw docker log line as `[timestamp | container] message`
fn format_log_line(line: &str, container_name: &str, use_color: bool) -> String {
    let (timestamp, message) =
        parse_docker_log_line(line).unwrap_or_else(|| (get_timestamp(), line));

    if use_color {
        format!(
            "[{} | {}] {}",
            color_println_fmt(Color::Cyan, &timestamp),
            color_println_fmt(Color::Green, container_name),
            message
        )
    } else {
        format!("[{timestamp} | {container_name}] {message}")
    }
}

/// Forwards each line from `reader` to `tx`, formatted as a log line
fn spawn_log_forwarder(
    reader: impl Read + Send + 'static,
    container_name: Arc<String>,
    use_color: bool,
    tx: std::sync::mpsc::Sender<String>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            if tx
                .send(format_log_line(&line, &container_name, use_color))
                .is_err()
            {
                break; // Receiver closed
            }
        }
    })
}

/// Lists currently running docker containers
pub fn list_containers() -> anyhow::Result<Vec<String>> {
    if is_terminal() {
        color_println(Color::Magenta, "Listing docker containers...");
    }

    // Use docker to list container_ids
    let container_ids = Command::new(DOCKER)
        .args(["ps", "-q"])
        .output()
        .context("Failed to list docker containers")?;

    // Turn Output into String
    let container_id_list = String::from_utf8(container_ids.stdout)
        .context("Failed to create string of container id's")?;

    // Parse/sanitize container ids and collecto into Vec
    let ids = container_id_list
        .split_whitespace()
        .map(String::from)
        .collect::<Vec<String>>();

    Ok(ids)
}

/// Force removes all docker containers provided in argument
pub fn kill_containers(container_ids: Vec<String>) -> anyhow::Result<()> {
    if is_terminal() {
        color_println(Color::Yellow, "Killing docker containers...");
    } else {
        println!("Killing docker containers...")
    }

    Command::new(DOCKER)
        .args(["rm", "-f"])
        .args(&container_ids)
        .status()
        .context("Failed to remove containers")?;

    Ok(())
}

/// Resolves the target containers from the shared `containers` / `--stacks` / `--all`
/// args, without duplicates
pub fn resolve_containers(
    containers: Option<Vec<String>>,
    stacks: Option<Vec<String>>,
    all: bool,
) -> anyhow::Result<Vec<String>> {
    let mut containers = if all {
        list_containers()?
    } else if let Some(containers) = containers {
        containers
    } else if let Some(stacks) = stacks {
        let mut containers = vec![];
        for stack in &stacks {
            containers.extend(get_containers_from_stack(stack)?);
        }
        containers
    } else {
        anyhow::bail!("Must specify containers, use --stacks (-s) or use --all (-a)")
    };

    let mut seen = std::collections::HashSet::new();
    containers.retain(|c| seen.insert(c.clone()));
    Ok(containers)
}

/// Gets container names from a given stack
pub fn get_containers_from_stack(stack: &str) -> anyhow::Result<Vec<String>> {
    let output = Command::new(DOCKER)
        .args([
            "ps",
            "-q",
            "--filter",
            &format!("label=com.docker.compose.project={}", &stack),
        ])
        .output()
        .context(format!("Failed to containers in stack: {}", &stack))?;

    let container_ids =
        String::from_utf8(output.stdout).expect("Failed to parse container name from output");

    let container_ids_vec = container_ids.split_whitespace().map(String::from);

    let containers = container_ids_vec
        .filter_map(|id| get_container_name(&id).ok())
        .collect();

    Ok(containers)
}

/// Gets the name of a docker container by the container_id passed as argument
pub fn get_container_name(container_id: &str) -> anyhow::Result<String> {
    // get container name by referencing id
    let output = Command::new(DOCKER)
        .args(["inspect", "--format", "{{.Name}}", container_id])
        .output()
        .context("Failed to inspect container")?;

    // parse output into clean String
    let name = String::from_utf8(output.stdout)
        .context("Failed to parse container name from output")?
        .trim()
        .trim_start_matches('/') // Docker names start with '/'
        .to_string();

    Ok(name)
}

/// Updates a container by the container_name provided as argument
pub fn update_container_by_name(container_name: &str) -> anyhow::Result<u8> {
    let mut is_updated: u8 = 0;
    // get container image string by referenciing the container_name
    let image_output = Command::new(DOCKER)
        .args(["inspect", "--format", "{{.Config.Image}}", container_name])
        .output()
        .context("Failed to inspect container")?;

    // parse output into clean String
    let image_name = String::from_utf8(image_output.stdout)
        .context("Failed to parse image name from output")?
        .trim()
        .to_string();

    if is_terminal() {
        color_println(
            Color::Cyan,
            &format!("Pulling image for {}: {}", &container_name, &image_name),
        );
    } else {
        println!("Pulling image for {}: {}", &container_name, &image_name)
    }

    // pull new image for container
    let mut logs_process = Command::new(DOCKER)
        .args(["pull", &image_name])
        .stdout(Stdio::piped())
        .spawn()
        .context(format!("Failed to pull image: {}", &image_name))?;

    if let Some(stdout) = logs_process.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            println!("{line}");
            if line.contains("Status: Downloaded newer image") {
                is_updated = 1
            }
        }
    }

    let _ = logs_process.kill();
    let _ = logs_process.wait();

    Ok(is_updated)
}

/// Spawns threads to handle container logs
pub fn spawn_container_logger(
    container: &str,
    is_container_id: bool,
    use_color: bool,
    tail: u32,
    tx: std::sync::mpsc::Sender<String>,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    let container_identifier = Arc::new(container.to_string());

    let handle = std::thread::spawn(move || {
        let container_name = if is_container_id {
            match get_container_name(&container_identifier) {
                Ok(name) => Arc::new(name),
                Err(_) => Arc::clone(&container_identifier),
            }
        } else {
            Arc::clone(&container_identifier)
        };

        let mut logs_process = match Command::new(DOCKER)
            .args([
                "logs",
                &container_name,
                "--timestamps",
                "--tail",
                &tail.to_string(),
                "--follow",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(proc) => proc,
            Err(_) => {
                let _ = tx.send(if use_color {
                    color_println_fmt(
                        Color::Red,
                        &format!("[ERROR] - Failed to log {container_name}"),
                    )
                } else {
                    format!("[ERROR] - Failed to log {container_name}")
                });
                return;
            }
        };

        let mut handles: Vec<std::thread::JoinHandle<()>> = vec![];

        if let Some(stdout) = logs_process.stdout.take() {
            handles.push(spawn_log_forwarder(
                stdout,
                Arc::clone(&container_name),
                use_color,
                tx.clone(),
            ));
        }

        if let Some(stderr) = logs_process.stderr.take() {
            handles.push(spawn_log_forwarder(
                stderr,
                Arc::clone(&container_name),
                use_color,
                tx.clone(),
            ));
        }

        for handle in handles {
            let _ = handle.join();
        }

        let _ = logs_process.kill();
        let _ = logs_process.wait();
    });

    Ok(handle)
}

/// Shape of stats data
#[derive(Debug, Clone)]
pub struct StatsData {
    pub container_name: String,
    pub cpu: String,
    pub memory: String,
}

/// Parse stats data
pub fn parse_stats_data(stats: &str) -> anyhow::Result<StatsData> {
    let parsed = stats
        .trim_start_matches("/")
        .split_whitespace()
        .collect::<Vec<&str>>();

    Ok(StatsData {
        container_name: parsed[0].to_string(),
        cpu: parsed[1].to_string(),
        memory: parsed[2].to_string(),
    })
}

/// Shape of inspected data
#[derive(Debug, Clone)]
pub struct InspectData {
    pub container_name: String,
    pub status: String,
    pub restart_policy: String,
    pub health: String,
    pub uptime: String,
    pub ports: String,
}

/// Parses inspected data
pub fn parse_inspect_data(stats: &str) -> anyhow::Result<InspectData> {
    let parsed = stats
        .trim_start_matches("/")
        .split(",")
        .collect::<Vec<&str>>();

    Ok(InspectData {
        container_name: parsed[0].to_string(),
        status: parsed[1].to_string(),
        restart_policy: parsed[2].to_string(),
        health: parsed[3].to_string(),
        uptime: calc_uptime(parsed[4])?,
        ports: parsed[5].to_string(),
    })
}

/// Calculate uptime for a container
fn calc_uptime(start_time: &str) -> anyhow::Result<String> {
    let start_time =
        DateTime::parse_from_rfc3339(start_time).context("Failed to parse start_time")?;
    let now = Utc::now();
    let duration = now.signed_duration_since(start_time.with_timezone(&Utc));

    let days = duration.num_days();
    let hours = duration.num_hours() % 24;
    let minutes = duration.num_minutes() % 60;

    let uptime = if days > 0 {
        format!("{days}D {hours}H {minutes}m")
    } else if hours > 0 {
        format!("{hours}H {minutes}m")
    } else {
        format!("{minutes}m")
    };

    Ok(uptime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_timestamp_into_local_time() {
        let line = "2027-01-01T11:23:41.123456789Z hello world";
        let (timestamp, message) = parse_docker_log_line(line).unwrap();

        let expected = DateTime::parse_from_rfc3339("2027-01-01T11:23:41Z")
            .unwrap()
            .with_timezone(&Local)
            .format(TIMESTAMP_FORMAT)
            .to_string();

        assert_eq!(timestamp, expected);
        assert_eq!(message, "hello world");
    }

    #[test]
    fn parses_timestamp_with_empty_message() {
        let (_, message) = parse_docker_log_line("2027-01-01T11:23:41.000000000Z").unwrap();
        assert_eq!(message, "");
    }

    #[test]
    fn rejects_lines_without_timestamp() {
        assert!(parse_docker_log_line("plain log line").is_none());
        assert!(parse_docker_log_line("").is_none());
    }

    #[test]
    fn falls_back_to_raw_line_without_timestamp() {
        let output = format_log_line("plain log line", "web", false);
        assert!(output.ends_with("| web] plain log line"));
    }
}
