use super::{Syntax, convert};

#[track_caller]
fn check(source: &str, expected: &str) {
    let actual = convert(source, Syntax::Text).map_err(|e| e.display_chain().to_string());
    assert_eq!(actual.as_deref(), Ok(expected), "{source}");
}

#[test]
fn values() {
    check("{{package.name}}", "{{package.name}}");
    check("{{ package.name }}", "{{package.name}}");
    check("{{{body}}}{{&body}}", "{{body}}{{body}}");
    check("{{literal body}}", "{{body}}");
    check(
        "a-{{dash_escape package.repo}}-{{colors.github}}",
        "a-{{package.repo | dash_escape}}-{{colors.github}}",
    );
    check("{{package.authors.[0]}}", "{{package.authors[0]}}");
    check("{{colors.docs-rs}}", "{{colors[\"docs-rs\"]}}");
    check("{{lookup colors \"a\"}}", "{{colors[\"a\"]}}");
    check(
        "a\n{{literal header_marker~}}\nb",
        "a\n{{header_marker -}}\nb",
    );
    check("a\n{{~a~}}\nb", "a\n{{- a -}}\nb");
}

#[test]
fn blocks() {
    check(
        "{{#if body}}\n<br>\n{{else}}\nnone\n{{/if}}\n",
        "{% if body %}\n<br>\n{% else %}\nnone\n{% endif %}\n",
    );
    check(
        "{{#if (eq package.name \"a\")}}a{{else if body}}b{{/if}}",
        "{% if package.name == \"a\" %}a{% elif body %}b{% endif %}",
    );
    check(
        "{{#if custom}}{{custom}}{{/if}}",
        "{% if custom is defined and custom %}{{custom}}{% endif %}",
    );
    check(
        "{{#unless custom}}a{{/unless}}",
        "{% if not (custom is defined and custom) %}a{% endif %}",
    );
    check(
        "{{#with wordmark}}{{html}}{{/with}}",
        "{% if wordmark %}{{wordmark.html}}{% endif %}",
    );
}

#[test]
fn loops() {
    check(
        "{{#each badges}}\n{{literal this.html}}\n{{/each}}\n",
        "{% for badge in badges %}\n{{badge.html}}\n{% endfor %}\n",
    );
    check(
        "{{#each package.authors}}{{#unless @first}}, {{/unless}}{{this}}{{/each}}",
        "{% for author in package.authors %}{% if not loop.first %}, {% endif %}{{author}}{% endfor %}",
    );
    check(
        "{{#each badges as |b|}}{{b.html}}{{../package.name}}{{@root.body}}{{/each}}",
        "{% for b in badges %}{{b.html}}{{package.name}}{{body}}{% endfor %}",
    );
    check(
        "{{#each badges}}{{html}}{{else}}{{body}}{{/each}}",
        "{% for badge in badges %}{{badge.html}}{% else %}{{body}}{% endfor %}",
    );
    check(
        "{{#each rows}}{{#each this}}{{this}}{{/each}}{{/each}}",
        "{% for row in rows | default([]) %}{% for item in row %}{{item}}{% endfor %}{% endfor %}",
    );
}

/// Both engines remove lines with only a tag on them, but otherwise differ in
/// how they treat whitespace.
#[test]
fn whitespace() {
    check("a{{#if body}}b{{/if}}\nc", "a{% if body %}b{% endif +%}\nc");
    check(
        "  {{#if body}}b{{/if}}\nc",
        "  {%+ if body %}b{% endif +%}\nc",
    );
    check(
        "  {{#if body}}  \nb\n  {{/if}}",
        "  {% if body %}\nb\n  {% endif %}",
    );
    check(
        "a\n{{~#if body~}}\nb{{/if}}",
        "a\n{%- if body -%}\nb{% endif %}",
    );
}

#[test]
fn comments_and_text() {
    check("{{! a }}\nb", "{# a #}\nb");
    check("{{!-- a }} b --}}", "{# a }} b #}");
    check("{#a} {%b%}", "{{ \"{#\" }}a} {{ \"{%\" }}b%}");
    check("\\{{a}}", "{{ \"{{\" }}a}}");
    check("{a} } $", "{a} } $");
    check("{\\{{a}}", "{{ \"{\" }}{{ \"{{\" }}a}}");
}

#[test]
fn workflows() {
    let check = |source: &str, expected: &str| {
        assert_eq!(convert(source, Syntax::Workflow).unwrap(), expected);
    };

    check(
        "group: ${{ github.ref }}-{{branch}}\n",
        "group: ${{ github.ref }}-{{branch}}\n",
    );
    check(
        "toolchain: {{{{raw}}}}${{matrix.rust}}{{{{/raw}}}}\n",
        "toolchain: ${{matrix.rust}}\n",
    );
    check(
        "a: {{{{raw}}}}{{b}}{{{{/raw}}}}\n",
        "a: {%+ raw +%}{{b}}{%+ endraw +%}\n",
    );
    check(
        "a:\n  {{{{raw}}}}\n  {{b}}\n  {{{{/raw}}}}\nc",
        "a:\n  {% raw %}\n  {{b}}\n  {% endraw %}\nc",
    );
}

#[test]
fn unsupported() {
    for (source, expected) in [
        ("a\n{{> partial}}", "line 2"),
        ("{{#if a}}", "missing `{{/if}}`"),
        ("{{#if a}}{{/each}}", "unexpected `{{/each}}`"),
        ("{{/if}}", "unexpected `{{/if}}`"),
        ("{{else}}", "unexpected `{{else}}`"),
        ("{{{else}}}", "`else` cannot be the name"),
        ("{{custom a b}}", "unsupported helper `custom`"),
        ("{{#custom a}}{{/custom}}", "unsupported block"),
        ("{{@key}}", "@key"),
        ("{{my-variable}}", "`my-variable` cannot be the name"),
        ("{{../a}}", "outside of the template"),
        ("{{a", "unclosed"),
        ("{{}}", "expected an expression"),
    ] {
        let error = convert(source, Syntax::Text).unwrap_err();
        let error = error.display_chain().to_string();
        assert!(error.contains(expected), "{source}: {error}");
    }
}
