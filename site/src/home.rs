use wasm_bindgen_futures::{JsFuture, spawn_local};
use yew::prelude::*;

use sockel::{
    Button, ButtonVariant, Card, CardGrid, Cluster, CodeSnippet, Gap, GridSize, Inset, SectionHead,
    Stack,
};

use crate::{GITHUB, class};

const INSTALL: &str = "curl -fsSL https://udoprog.github.io/kick/install.sh | sh";
const FROM_SOURCE: &str = "cargo install --locked --git https://github.com/udoprog/kick";

/// The strengths, as the crate docs give them.
const STRENGTHS: &[(&str, &str)] = &[
    (
        "No configuration needed",
        "Run it in any git repository. A Kick.toml only changes the defaults, and one in your home configuration applies to all of your projects.",
    ),
    (
        "Nothing happens behind your back",
        "Every change kick proposes is shown as a diff and staged for you to review, and only written with --save.",
    ),
    (
        "The README follows the docs",
        "It is generated from the crate documentation, with rustdoc links rendered as docs.rs links, so the two never disagree.",
    ),
    (
        "One command, every repo",
        "Check, upgrade or run any command over all of your repositories, or a selection by path, name or set, and retry just the ones that failed.",
    ),
    (
        "CI on your machine",
        "Run the jobs of your GitHub workflows locally, matrix included, and keep the actions they use up to date.",
    ),
    (
        "Ship it",
        "Bump versions, make release commits and tags, publish workspaces in dependency order, build zip, tar.gz, rpm, deb and msi packages, and install or deploy over ssh as a systemd service.",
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
        about: "kick reports what is missing or out of date and stages the fixes for you to review.",
        transcript: "> kick check
./README.md: Missing README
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
Workflow: ci
  Job: test {os=ubuntu-latest}
  Job: test {os=windows-latest}
  Job: fmt
> kick run --job fmt --dry-run
# In .
cargo fmt --check",
        chapter: ("workflows", "Running GitHub workflows locally"),
    },
    Demo {
        title: "Work across every repo",
        about: "Any command runs over all of your repositories, and the ones that failed are remembered.",
        transcript: "> kick run git status --short
# In repos/alpha
git status --short
# In repos/beta
git status --short
?? notes.txt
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
                        { "kick keeps every one of your repositories in shape, with a valid \
                           configuration, up-to-date dependencies and a consistent style, and takes \
                           the chores around them off your hands, from running CI on your own \
                           machine to cutting a release." }
                    </p>
                    <Cluster>
                        <Button variant={ButtonVariant::Primary} href="#/manual/">{ "Read the manual" }</Button>
                        <Button href="#install">{ "Install" }</Button>
                        <Button variant={ButtonVariant::Ghost} href={GITHUB}>{ "GitHub" }</Button>
                    </Cluster>
                </Stack>
            </section>

            <section class={class::SECTION}>
                <Stack gap={Gap::Loose}>
                    <SectionHead title={html! { "Why kick" }} />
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
                    <SectionHead title={html! { "See it work" }} />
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
                        <CodeSnippet code={INSTALL} class={classes!(class::TERMINAL, sockel::class::GROW)} />
                        <CopyButton text={INSTALL} />
                    </Cluster>
                    <p class={class::MUTED}>
                        { "Set " }<code>{ "KICK_INSTALL_DIR" }</code>{ " to install elsewhere, or " }
                        <code>{ "KICK_VERSION" }</code>
                        { " to a release tag such as 2026-05-04 to pin one. On Windows, download the zip from the " }
                        <a href={format!("{GITHUB}/releases")}>{ "releases" }</a>
                        { ". Once installed, " }<code>{ "kick update" }</code>{ " upgrades kick itself." }
                    </p>
                    <p>{ "Or build it from source with cargo:" }</p>
                    <Cluster nowrap=true class={class::COMMAND}>
                        <CodeSnippet code={FROM_SOURCE} class={classes!(class::TERMINAL, sockel::class::GROW)} />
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
