mod build;
mod config;
mod packages;
mod prerender;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn error(message: impl Into<String>) -> Box<dyn std::error::Error> {
    io::Error::other(message.into()).into()
}

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use serde::Deserialize;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolution,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    manifest_path: PathBuf,
    metadata: serde_json::Value,
    default_run: Option<String>,
}

#[derive(Deserialize)]
struct Resolution {
    root: Option<String>,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    dependencies: Vec<String>,
}

const HELP: &str = "Usage: cargo rustjx new [project-name]\n       cargo rustjx build\n       cargo rustjx dev\n       cargo rustjx esbuild [args...]";

fn main() -> ExitCode {
    let mut args: Vec<_> = env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "rustjx") {
        args.remove(0);
    }
    let result = match args.as_slice() {
        [] => {
            println!("{HELP}");
            Ok(())
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [flag] if flag == "--version" || flag == "-V" => {
            println!("cargo-rustjx {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [cmd] if cmd == "new" => prompt_name()
            .map_err(Into::into)
            .and_then(|name| create(&name)),
        [cmd, name] if cmd == "new" => create(name),
        [cmd] if cmd == "build" => build::assets(packages::Dependencies::Installed, true),
        [cmd, args @ ..] if cmd == "esbuild" => packages::esbuild()
            .and_then(|bin| run(Command::new(bin).args(args)).map_err(Into::into)),
        [cmd] if cmd == "dev" => dev(),
        _ => Err(error(HELP)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cargo-rustjx: {error}");
            ExitCode::FAILURE
        }
    }
}

fn prompt_name() -> io::Result<String> {
    print!("What is your project named? (my-app) ");
    io::stdout().flush()?;
    let mut name = String::new();
    if io::stdin().read_line(&mut name)? == 0 {
        return Err(io::Error::other(
            "Pass a project name or enter one at the prompt.",
        ));
    }
    let name = name.trim();
    Ok(if name.is_empty() { "my-app" } else { name }.to_owned())
}

fn run(command: &mut Command) -> io::Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|error| io::Error::other(format!("could not start {program}: {error}")))?;
    if !status.success() {
        return Err(io::Error::other(format!("{program} exited with {status}")));
    }
    Ok(())
}

fn create(name: &str) -> Result<()> {
    let target = Path::new(name);
    // Cargo validates package names and refuses an existing destination.
    run(Command::new("cargo").args(["new", "--bin", "--vcs", "none", "--", name]))?;
    let mut manifest = fs::OpenOptions::new()
        .append(true)
        .open(target.join("Cargo.toml"))?;
    writeln!(manifest, "\n[dependencies.rustjx]\nversion = \"0.2.2\"")?;
    fs::create_dir(target.join("app"))?;
    for (path, contents) in [
        ("src/main.rs", include_str!("../template/main.rs")),
        ("app/page.tsx", include_str!("../template/page.tsx")),
        ("app/style.css", include_str!("../template/style.css")),
        ("package.json", include_str!("../template/package.json")),
        ("tsconfig.json", include_str!("../template/tsconfig.json")),
        (".gitignore", "/node_modules/\n/target/\n/dist/\n"),
    ] {
        fs::write(target.join(path), contents)?;
    }
    env::set_current_dir(target)?;
    if let Err(cause) = build::assets(packages::Dependencies::Installed, true)
        .and_then(|()| run(Command::new("cargo").arg("build")).map_err(Into::into))
    {
        return Err(error(format!(
            "Project created at {}. Fix the setup error and rerun `cargo rustjx dev` there: {cause}",
            target.display()
        )));
    }
    println!(
        "\nCreated {}. Run:\n\n  cd {:?}\n  cargo run\n\nAfter editing app/page.tsx, use cargo rustjx dev to rebuild and serve.",
        target.display(),
        target
    );
    Ok(())
}

// Use the browser navigation runtime from the exact dependency Cargo
// resolved for this app, including a workspace or locally patched engine.
fn project() -> io::Result<(PathBuf, bool, Option<String>)> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--manifest-path",
            "Cargo.toml",
        ])
        .output()?;
    if !output.status.success() {
        io::stderr().write_all(&output.stderr)?;
        return Err(io::Error::other(
            "could not resolve application dependencies",
        ));
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)?;
    let root = metadata
        .resolve
        .nodes
        .iter()
        .find(|node| Some(&node.id) == metadata.resolve.root.as_ref())
        .ok_or_else(|| io::Error::other("Run this command from an application package."))?;
    let binary = metadata
        .packages
        .iter()
        .find(|p| p.id == root.id)
        .and_then(|p| p.default_run.clone());
    metadata
        .packages
        .iter()
        .find(|pkg| pkg.name == "rustjx" && root.dependencies.contains(&pkg.id))
        .and_then(|pkg| {
            Some((
                pkg.manifest_path.parent()?.join("react/navigation.ts"),
                pkg.metadata
                    .pointer("/rustjx/static_html_protocol")
                    .and_then(|n| n.as_u64())
                    == Some(1),
                binary,
            ))
        })
        .ok_or_else(|| io::Error::other("This application must depend on rustjx."))
}

fn dev() -> Result<()> {
    build::assets(packages::Dependencies::Install, false)?;
    run(Command::new("cargo").arg("run"))?;
    Ok(())
}
