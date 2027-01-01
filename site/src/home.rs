use wasm_bindgen_futures::{JsFuture, spawn_local};
use yew::prelude::*;

use sockel_yew023::{
    Button, ButtonVariant, Card, CardGrid, Cluster, CodeSnippet, Gap, GridSize, Inset, SectionHead,
    Stack,
};

use crate::{GITHUB, class, github_logo};

const INSTALL: &str = "curl -fsSL https://udoprog.github.io/kick/install.sh | sh";
const FROM_SOURCE: &str = "cargo install --locked --git https://github.com/udoprog/kick";

/// The strengths, as the crate docs give them.
const STRENGTHS: &[(&str, &str)] = &[
    (
        "No configuration needed",
        "Run kick in any git repository using its built-in defaults. Add a Kick.toml only when you want to override a default, or keep shared defaults in your global configuration file.",
    ),
    (
        "Changes are staged first",
        "Every edit kick proposes is shown as a diff and saved outside the repository for you to review. Files are only modified when you pass --save.",
    ),
    (
        "README generated from crate docs",
        "README.md is generated from your crate's top-level documentation comments, with rustdoc item links rewritten to docs.rs URLs so the two stay in sync.",
    ),
    (
        "One command across many repos",
        "Check, upgrade, or run shell commands across multiple repositories at once. Filter by path, name, or saved repo groups, and retry just the ones that failed.",
    ),
    (
        "Run GitHub workflows locally",
        "Run jobs from .github/workflows on your own machine, including matrix combinations, and update pinned GitHub Actions versions automatically.",
    ),
    (
        "Version, package, and deploy",
        "Bump versions, tag releases, and publish workspace crates in dependency order. Build zip, tar.gz, rpm, deb, msi, and msix packages, or deploy binaries over SSH with systemd.",
    ),
];

struct Demo {
    title: &'static str,
    about: &'static str,
    transcript: &'static str,
    chapter: (&'static str, &'static str),
}

/// Sessions taken from the manual's chapters, which explain them.
const DEMOS: &[Demo] = &[
    Demo {
        title: "Check a repository",
        about: "kick reports missing or outdated metadata and stages proposed fixes for review.",
        transcript: "> kick check
warning: missing README
  --> ./README.md
./Cargo.toml:
  package.description: missing
  ...
./Cargo.toml:
    +readme = \"README.md\"
    +repository = \"https://github.com/example/hello\"
./README.md: New file
    +# hello
    +Say hello to the world.
    ...
> kick changes --save",
        chapter: ("first-check", "Your first check"),
    },
    Demo {
        title: "Run CI before you push",
        about: "kick reads .github/workflows and runs their jobs on your machine.",
        transcript: "> kick run --list-jobs
▸ .
  ci
    ├─ test {os=ubuntu-latest}
    ├─ test {os=windows-latest}
    └─ fmt
> kick run --job fmt
✓   0.4s ci / fmt › cargo fmt --check · exit code 0
✓   0.4s ci / fmt · 1 step run
✓   0.4s kick job fmt .",
        chapter: ("workflows", "Running GitHub workflows locally"),
    },
    Demo {
        title: "Work across many repos",
        about: "Run any command across multiple repositories. Repositories where a command fails are saved to the \"bad\" set so you can retry them.",
        transcript: "> kick run cargo test
✓   2.1s repos/alpha cargo test 1/2 · exit code 0
✗   3.2s repos/beta  cargo test 2/2 · exit code 101
error: test failed, to rerun pass `--lib`
✗   3.2s kick cargo test · 1 ok · 1 failed
> kick run --set bad cargo test",
        chapter: ("many-repos", "Managing many repositories"),
    },
];

#[function_component]
fn CopyButton(props: &CopyProps) -> Html {
    let label = use_state(|| "Copy");

    let onclick = {
        let label = label.clone();
        let text = props.text.clone();

        Callback::from(move |_: MouseEvent| {
            let Some(window) = web_sys::window() else {
                return;
            };

            let promise = window.navigator().clipboard().write_text(&text);
            let label = label.clone();

            spawn_local(async move {
                match JsFuture::from(promise).await {
                    Ok(_) => label.set("Copied"),
                    Err(_) => label.set("Press Ctrl+C"),
                }
            });
        })
    };

    html! {
        <Button {onclick}>{ *label }</Button>
    }
}

#[derive(Properties, PartialEq)]
struct CopyProps {
    text: AttrValue,
}

#[function_component]
pub fn Home() -> Html {
    html! {
        <main class={class::HOME}>
            <section class={class::HERO}>
                <Stack gap={Gap::Loose}>
                    <h1 class={class::HERO_TITLE}>{ "Give your projects a good 🦶" }</h1>
                    <p class={class::LEAD}>
                        { "kick is a command-line tool for maintaining Rust repositories. It checks \
                           and updates repository files, runs GitHub Actions workflows locally, runs \
                           commands across multiple repositories, and handles versioning, packaging, \
                           and deployment." }
                    </p>
                    <Cluster>
                        <Button variant={ButtonVariant::Primary} href="#/manual/">{ "Read the manual" }</Button>
                        <Button href="#install">{ "Install" }</Button>
                        <Button variant={ButtonVariant::Ghost} href={GITHUB} icon={github_logo()}>{ "GitHub" }</Button>
                    </Cluster>
                </Stack>
            </section>

            <section class={class::SECTION}>
                <Stack gap={Gap::Loose}>
                    <SectionHead title={html! { "What kick does" }} />
                    <CardGrid size={GridSize::Wide}>
                        { for STRENGTHS.iter().map(|(title, text)| html! {
                            <Card tag="li" gap={Gap::Snug}>
                                <strong>{ *title }</strong>
                                <p class={class::MUTED}>{ *text }</p>
                            </Card>
                        }) }
                    </CardGrid>
                </Stack>
            </section>

            <section class={class::SECTION}>
                <Stack gap={Gap::Loose}>
                    <SectionHead title={html! { "Examples" }} />
                    <div class={class::DEMOS}>
                        { for DEMOS.iter().map(|demo| html! {
                            <Card gap={Gap::Tight} inset={Inset::Compact}>
                                <strong>{ demo.title }</strong>
                                <p class={class::MUTED}>{ demo.about }</p>
                                <CodeSnippet code={demo.transcript} class={class::TERMINAL} />
                                <a href={format!("#/manual/{}", demo.chapter.0)}>
                                    { format!("{} →", demo.chapter.1) }
                                </a>
                            </Card>
                        }) }
                    </div>
                </Stack>
            </section>

            <section class={class::SECTION} id="install">
                <Stack gap={Gap::Loose} flush=true>
                    <SectionHead title={html! { "Install" }} />
                    <p>
                        { "On Linux and macOS, install the latest release into " }
                        <code>{ "~/.local/bin" }</code>
                        { ":" }
                    </p>
                    <Cluster nowrap=true class={class::COMMAND}>
                        <CodeSnippet code={INSTALL} class={classes!(class::TERMINAL, sockel_yew023::class::GROW)} />
                        <CopyButton text={INSTALL} />
                    </Cluster>
                    <p class={class::MUTED}>
                        { "Set " }<code>{ "KICK_INSTALL_DIR" }</code>{ " to install elsewhere, or " }
                        <code>{ "KICK_VERSION" }</code>
                        { " to a release tag such as 0.3.13 to pin a version. On Windows, download the zip archive from the " }
                        <a href={format!("{GITHUB}/releases")}>{ "releases page" }</a>
                        { ". Once installed, " }<code>{ "kick self-update" }</code>{ " upgrades kick itself." }
                    </p>
                    <p>{ "Or build it from source with cargo:" }</p>
                    <Cluster nowrap=true class={class::COMMAND}>
                        <CodeSnippet code={FROM_SOURCE} class={classes!(class::TERMINAL, sockel_yew023::class::GROW)} />
                        <CopyButton text={FROM_SOURCE} />
                    </Cluster>
                    <p>
                        <a href="#/manual/installing">{ "Installing kick →" }</a>
                    </p>
                </Stack>
            </section>
        </main>
    }
}
