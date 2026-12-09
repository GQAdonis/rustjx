use std::{
    collections::BTreeMap,
    env,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use sha2::{Digest, Sha256};

use crate::{Result, config::Config, error, packages};

// WHATWG path percent-encode set, including literal percent and backslash.
const PATH_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\');

fn route(dir: &Path) -> Result<(String, String)> {
    let mut url = String::new();
    let mut shape = String::new();
    for segment in dir.iter() {
        let segment = segment
            .to_str()
            .ok_or_else(|| error("Route filenames must be UTF-8"))?;
        url.push('/');
        shape.push('/');
        if let Some(name) = segment.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if name.is_empty()
                || !name.bytes().enumerate().all(|(i, b)| {
                    b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit())
                })
            {
                return Err(error(format!("Invalid route parameter: {segment}")));
            }
            write!(url, "{{{name}}}")?;
            shape.push_str("{}");
        } else {
            let encoded = utf8_percent_encode(segment, PATH_SEGMENT).to_string();
            url.push_str(&encoded);
            shape.push_str(&encoded);
        }
    }
    if url.is_empty() {
        return Ok(("/".into(), "/".into()));
    }
    Ok((url, shape))
}

fn scan(dir: &Path, pages: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                scan(&path, pages)?;
            }
        } else if entry.file_name() == "page.tsx" && path.is_file() {
            pages.push(path);
        }
    }
    Ok(())
}

fn js(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

fn import_path(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .ok_or_else(|| error("Import paths must be UTF-8"))?;
    Ok(path.replace(std::path::MAIN_SEPARATOR, "/"))
}

#[derive(Default)]
struct Tree {
    components: BTreeMap<PathBuf, String>,
    views: String,
    registrations: String,
    pages: Vec<String>,
}

impl Tree {
    fn component(&mut self, path: &Path) -> &str {
        let index = self.components.len();
        self.components
            .entry(path.to_owned())
            .or_insert_with(|| format!("Component{index}"))
    }

    fn view(&mut self, name: &str, file: &Path) -> Result<()> {
        let mut tree = if file.is_file() {
            format!(
                "createElement({}, {{ ...props, key: pageKey }})",
                self.component(file)
            )
        } else {
            "createElement('h1', null, '404')".into()
        };
        for dir in file
            .parent()
            .unwrap()
            .ancestors()
            .take_while(|dir| dir.starts_with("app"))
        {
            let layout = dir.join("layout.tsx");
            if layout.is_file() {
                tree = format!("createElement({}, null, {tree})", self.component(&layout));
            }
        }
        writeln!(self.views, "case {}: return {tree};", js(name))?;
        Ok(())
    }

    fn discover() -> Result<Self> {
        let mut tree = Self::default();
        let mut files = Vec::new();
        scan(Path::new("app"), &mut files)?;
        files.sort();
        let mut shapes = BTreeMap::new();
        for file in files {
            let dir = file.parent().unwrap();
            let (name, shape) = route(dir.strip_prefix("app")?)?;
            if let Some(previous) = shapes.insert(shape, file.clone()) {
                return Err(error(format!(
                    "Conflicting route {name}: {} and {}",
                    previous.display(),
                    file.display()
                )));
            }
            tree.view(&name, &file)?;
            let loader = dir.join("page.rs");
            if loader.is_file() {
                let path = format!("../{}", import_path(&loader)?);
                writeln!(
                    tree.registrations,
                    "let app = {{ #[path = {path:?}] mod loader; app.page({name:?}, loader::load) }};"
                )?;
            } else {
                writeln!(tree.registrations, "let app = app.file_page({name:?});")?;
            }
            tree.pages.push(name);
        }
        tree.view("#not-found", Path::new("app/not-found.tsx"))?;
        Ok(tree)
    }

    fn shared(&self) -> Result<String> {
        let mut source = String::from("import {createElement, Fragment} from 'react';\n");
        for (file, component) in &self.components {
            writeln!(
                source,
                "import {component} from {};",
                js(&format!("./{}", import_path(file)?))
            )?;
        }
        writeln!(
            source,
            "function view({{view, props}}, pageKey) {{ switch(view) {{ {} default: throw new Error('Unknown page ' + view); }} }}",
            self.views
        )?;
        Ok(source)
    }
}

fn bundle(tool: &Path, source: &str, modules: &Path) -> Result<String> {
    let mut child = Command::new(tool)
        .args([
            "--bundle",
            "--minify",
            "--format=iife",
            "--platform=browser",
            "--target=es2020",
            "--jsx=automatic",
            "--define:process.env.NODE_ENV=\"production\"",
        ])
        .arg(format!("--alias:react={}", modules.join("react").display()))
        .arg(format!(
            "--alias:react-dom/server={}",
            modules
                .join("react-dom/cjs/react-dom-server-legacy.browser.production.js")
                .display()
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let write = child.stdin.take().unwrap().write_all(source.as_bytes());
    let result = child.wait_with_output()?;
    if !result.status.success() {
        return Err(error(format!("esbuild exited with {}", result.status)));
    }
    write?;
    Ok(String::from_utf8(result.stdout)?)
}

fn publish(path: &Path, body: &str) -> Result<()> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A separate account may serve public assets. Respect the build process's umask.
        temp.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = temp.tempfile_in(parent)?;
    file.write_all(body.as_bytes())?;
    file.persist(path)?;
    Ok(())
}

pub fn assets(dependencies: packages::Dependencies, production: bool) -> Result<()> {
    fs::create_dir_all("dist")?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open("dist/.rustjx-build.lock")?;
    lock.lock()?;
    let config = Config::read()?;
    let address = config.address()?;
    let tree = Tree::discover()?;
    let (navigation, supports_static, binary) = crate::project()?;
    let tool = packages::prepare(dependencies)?;
    let modules = env::current_dir()?.join("node_modules");
    let react = packages::installed_version(&modules.join("react"))?;
    let dom = packages::installed_version(&modules.join("react-dom"))?;
    if !react.starts_with("19.") || react != dom {
        return Err(error(format!(
            "Expected matching React 19 and React DOM 19, found {react} and {dom}"
        )));
    }
    let shared = tree.shared()?;
    let server = bundle(
        &tool,
        &format!(
            "{shared}\nimport {{renderToString}} from 'react-dom/server'; globalThis.rustjxRender = input => renderToString(view(input));"
        ),
        &modules,
    )?;
    let client = bundle(
        &tool,
        &format!(
            "{shared}\nimport {{startNavigation}} from {};\n{}",
            js(&import_path(&navigation)?),
            include_str!("client.js")
        ),
        &modules,
    )?;
    let styles = fs::read_to_string("app/style.css")?;
    for (body, ext) in [(&client, "js"), (&styles, "css")] {
        let hash = Sha256::digest(body.as_bytes());
        publish(
            &Path::new("dist/public/assets").join(format!("rustjx-v1-{hash:x}.{ext}")),
            body,
        )?;
    }
    let locale = config.i18n.default_locale.as_deref().unwrap_or("en");
    // Older engines only understand asset generation. Their build output stays compatible.
    let attached = if supports_static {
        "__rustjx_built_html!(app)"
    } else {
        "app"
    };
    let snapshot = format!(
        "__rustjx_snapshot!(({server:?},{client:?},{styles:?},&{:?}), |app| {{\nlet app = app.with_build_address({address:?});\n{}{attached}\n}}, {locale:?}, &{:?})\n",
        tree.pages, tree.registrations, config.i18n.supported_locales
    );
    let attachment = Path::new("dist/static-html.rs");
    if supports_static {
        publish(attachment, "|app| app")?;
    }
    publish(Path::new("dist/assets.rs"), &snapshot)?;
    if production && supports_static {
        if config.static_html {
            let origin =
                env::var("RUSTJX_PUBLIC_URL").unwrap_or_else(|_| format!("http://{address}"));
            let built =
                crate::prerender::generate(binary.as_deref(), &origin, &config.static_paths)?;
            if !built.is_empty() {
                publish(attachment, &format!("|app| app{built}"))?;
            }
        }
        crate::prerender::compile(binary.as_deref(), false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_encoding_and_conflict_keys() {
        let (url, shape) = route(Path::new("café/#100%?/{literal}/[id]")).unwrap();
        assert_eq!(url, "/caf%C3%A9/%23100%25%3F/%7Bliteral%7D/{id}");
        assert_eq!(
            shape,
            route(Path::new("café/#100%?/{literal}/[slug]")).unwrap().1
        );
        assert!(route(Path::new("[12]")).is_err());
    }
}
