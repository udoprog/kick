use std::fs;

use syntree::Span;

use super::*;

#[test]
fn matrix_test() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "1");
    tree.insert(["matrix", "b"], "2");

    let eval = Eval::new(&tree);

    assert_eq!(eval.test("matrix.a == '1'"), Ok(true));
    assert_eq!(eval.test("matrix.a != '2'"), Ok(true));
    assert_eq!(eval.test("matrix.a != matrix.b"), Ok(true));
    assert_eq!(eval.test("matrix.a == matrix.b"), Ok(false));
    assert_eq!(
        eval.test("matrix.a == matrix.b || matrix.a != matrix.b"),
        Ok(true)
    );
}

#[test]
fn or_test() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "bar"], "right");
    let eval = Eval::new(&tree);

    assert_eq!(
        eval.expr("matrix.foo || matrix.bar"),
        Ok(Expr::String(Cow::Borrowed(RStr::new("right"))))
    );
}

#[test]
fn and_test() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "foo"], "wrong");
    tree.insert(["matrix", "bar"], "right");

    let eval = Eval::new(&tree);

    assert_eq!(
        eval.expr("matrix.foo && matrix.bar"),
        Ok(Expr::String(Cow::Borrowed(RStr::new("right"))))
    );

    assert_eq!(eval.expr("matrix.baz && matrix.bar"), Ok(Expr::Null));
}

#[test]
fn group() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "foo"], "wrong");
    tree.insert(["matrix", "bar"], "right");

    let eval = Eval::new(&tree);

    assert_eq!(
        eval.expr("${{ matrix.foo }} && matrix.bar"),
        Ok(Expr::String(Cow::Borrowed(RStr::new("right"))))
    );

    assert_eq!(eval.expr("matrix.baz && matrix.bar"), Ok(Expr::Null));
}

#[test]
fn not() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "foo"], "");
    tree.insert(["matrix", "bar"], "right");

    let eval = Eval::new(&tree);

    assert_eq!(eval.expr("!matrix.foo"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("!matrix.bar"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("!matrix.baz"), Ok(Expr::Bool(true)));
}

#[test]
fn lazy_expansion() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "ref"], "refs/heads/main");
    tree.insert(["matrix", "ref2"], "refs/heads/feature");
    let eval = Eval::new(&tree);

    assert_eq!(
        eval.expr(
            r#"
        matrix.ref == 'refs/heads/main' && 'value_for_main_branch' ||
        'value_for_other_branches'
        "#
        ),
        Ok(Expr::String(Cow::Borrowed(RStr::new(
            "value_for_main_branch"
        ))))
    );

    assert_eq!(
        eval.expr(
            r#"
        matrix.ref2 == 'refs/heads/main' && 'value_for_main_branch' ||
        'value_for_other_branches'
        "#
        ),
        Ok(Expr::String(Cow::Borrowed(RStr::new(
            "value_for_other_branches"
        ))))
    );
}

#[test]
fn comparisons() {
    let eval = Eval::empty();
    assert_eq!(eval.expr("100"), Ok(Expr::Float(100.0)));
    assert!(eval.expr("nan").unwrap().as_f64().is_nan());
    assert!(eval.expr("'foo'").unwrap().as_f64().is_nan());
    assert!(eval.expr("null").unwrap().as_f64() == 0.0);
    assert_eq!(eval.expr("100 <= 100"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("100 < 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("100 >= 100"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("100 > 100"), Ok(Expr::Bool(false)));
    // null is treated as 0
    assert_eq!(eval.expr("null > 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("null < 100"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("null == 0"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("null == false"), Ok(Expr::Bool(true)));
    // nan can't be compared
    assert_eq!(eval.expr("nan > 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("nan < 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("nan == 0"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("nan == false"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("!nan"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("!!nan"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("nan == nan"), Ok(Expr::Bool(false)));
    // non-zero strings are nan
    assert_eq!(eval.expr("'foo' > 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("'foo' < 100"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("'foo' == 0"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("'foo' == false"), Ok(Expr::Bool(false)));
    assert_eq!(eval.expr("!!'foo'"), Ok(Expr::Bool(true)));
}

#[test]
fn lookup_star() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "first");
    tree.insert(["matrix", "b"], "second");
    let eval = Eval::new(&tree);

    let expected = Expr::Array(["first".into(), "second".into()].into());
    assert_eq!(eval.expr("matrix.*"), Ok(expected));
}

#[test]
fn function() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "true");
    tree.insert(["matrix", "b"], "false");
    tree.insert(["matrix", "c"], "[1, 2, 3, 4]");
    let eval = Eval::new(&tree);
    assert_eq!(eval.expr("fromJSON(matrix.a)"), Ok(Expr::Bool(true)));
    assert_eq!(eval.expr("fromJSON(matrix.b)"), Ok(Expr::Bool(false)));
    assert_eq!(
        eval.expr("fromJSON(matrix.b) || true"),
        Ok(Expr::Bool(true))
    );

    assert_eq!(
        eval.expr("fromJSON(matrix.c)"),
        Ok(Expr::Array(
            [1.0f64.into(), 2.0f64.into(), 3.0f64.into(), 4.0f64.into()].into()
        ))
    );
}

#[test]
fn function_contains() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "foo-bar");
    tree.insert(["matrix", "b"], "bar-baz");
    tree.insert(["matrix", "c"], "[1, 2, 3, 4]");

    let eval = Eval::new(&tree);

    assert_eq!(eval.expr("contains(matrix.a, 'foo')"), Ok(Expr::Bool(true)));
    assert_eq!(
        eval.expr("contains(matrix.a, 'baz')"),
        Ok(Expr::Bool(false))
    );
}

#[test]
fn function_contains_array() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "foo-bar");
    tree.insert(["matrix", "b"], "bar-baz");
    tree.insert(["matrix", "c"], "[1, 2, 3, 4]");
    tree.insert(["github", "event_name"], "pull_request");

    let eval = Eval::new(&tree);

    assert_eq!(
        eval.expr("contains(matrix.*, 'foo-bar')"),
        Ok(Expr::Bool(true))
    );

    assert_eq!(
        eval.expr("contains(matrix.*, 'baz')"),
        Ok(Expr::Bool(false))
    );

    assert_eq!(
        eval.expr("contains(fromJSON('[\"push\", \"pull_request\"]'), github.event_name)"),
        Ok(Expr::Bool(true))
    );
}

#[test]
fn test_eval() {
    let mut tree = Tree::new();
    tree.insert(["matrix", "a"], "hello");

    let eval = Eval::new(&tree);

    assert_eq!(
        eval.eval("${{ matrix.a }}-world-${{ matrix.b }}-bar"),
        Ok(Cow::Owned(RString::from("hello-world--bar")))
    );

    assert_eq!(
        eval.eval("${{ matrix.a }}-world-${{ matrix.b } }-bar"),
        Ok(Cow::Owned(RString::from(
            "hello-world-${{ matrix.b } }-bar"
        )))
    );

    assert_eq!(
        eval.eval("prefix-${{ matrix.a }}-world-${{ matrix.b } }-bar"),
        Ok(Cow::Owned(RString::from(
            "prefix-hello-world-${{ matrix.b } }-bar"
        )))
    );
}

#[test]
fn workflow_file_names_test() {
    let dir = PathBuf::from("repo/.github/workflows");

    let files = workflow_file_names(
        [
            "ci.yml",
            // Also listed twice if it is about to be written.
            "ci.yml",
            "release.yaml",
            "release.yaml",
            "both.yaml",
            "both.yml",
            "other.yml",
            "other.yaml",
            "README.md",
            "noext",
        ]
        .into_iter()
        .map(|name| dir.join(name)),
    );

    let expected = [
        ("both", "both.yml"),
        ("ci", "ci.yml"),
        ("other", "other.yml"),
        ("release", "release.yaml"),
    ];

    let left_out = [("both", "both.yaml"), ("other", "other.yaml")];

    let names = |names: &[(&str, &str)]| {
        let names = names.iter();
        let names = names.map(|&(id, name)| (id.to_owned(), name.to_owned()));
        names.collect::<BTreeMap<_, _>>()
    };

    assert_eq!(files.names, names(&expected));
    assert_eq!(files.left_out, names(&left_out));
}

#[test]
fn job_has_matrix_detection() {
    let parse = |src: &str| {
        let doc = nondestructive::yaml::from_slice(src).unwrap();
        let mapping = doc.as_ref().as_mapping().unwrap();
        build_job(
            "build",
            mapping,
            &HashSet::new(),
            &[],
            &RunDefaults::default(),
            Eval::empty(),
        )
        .unwrap()
    };

    let plain =
        parse("runs-on: ubuntu-latest\nsteps:\n  - run: cargo check --lib --all-features\n");
    assert!(!plain.has_matrix());

    let matrix_seq = parse(
        "runs-on: ubuntu-latest\nstrategy:\n  matrix:\n    feature: [a, b]\nsteps:\n  - run: cargo check --lib --no-default-features --features ${{ matrix.feature }}\n",
    );
    assert!(matrix_seq.has_matrix());

    let matrix_include = parse(
        "runs-on: ubuntu-latest\nstrategy:\n  matrix:\n    include:\n      - target: x86_64-unknown-linux-gnu\nsteps:\n  - run: cargo check --lib --target ${{ matrix.target }}\n",
    );
    assert!(matrix_include.has_matrix());
}

/// Build a job from the given lines.
fn job(src: &str) -> Result<Job> {
    job_with(src, &[], &[])
}

/// Build a job, ignoring some matrix variables and filtering by others.
fn job_with(src: &str, ignore: &[&str], filter: &[(&str, &str)]) -> Result<Job> {
    let doc = nondestructive::yaml::from_slice(src).unwrap();
    let mapping = doc.as_ref().as_mapping().unwrap();
    let ignore = ignore.iter().map(|&key| key.to_owned()).collect();
    let filter = filter.iter().map(|&(k, v)| (k.to_owned(), v.to_owned()));
    let filter = filter.collect::<Vec<_>>();
    build_job(
        "build",
        mapping,
        &ignore,
        &filter,
        &RunDefaults::default(),
        Eval::empty(),
    )
}

/// The combinations of a job with the given matrix.
fn combinations(matrix: &str, ignore: &[&str], filter: &[(&str, &str)]) -> Vec<String> {
    let src = format!("runs-on: a\nstrategy:\n  matrix: {matrix}\n");
    let job = job_with(&src, ignore, filter).unwrap();
    let matrices = job.matrices();
    matrices.map(|m| m.display().to_string()).collect()
}

#[test]
fn include_is_added_to_the_combinations_it_does_not_change() {
    // The example in the documentation of GitHub.
    let matrix = "
    fruit: [apple, pear]
    animal: [cat, dog]
    include:
      - color: green
      - color: pink
        animal: cat
      - fruit: apple
        shape: circle
      - fruit: banana
      - fruit: banana
        animal: cat
";

    assert_eq!(
        combinations(matrix, &[], &[]),
        [
            "{animal=cat, color=pink, fruit=apple, shape=circle}",
            "{animal=dog, color=green, fruit=apple, shape=circle}",
            "{animal=cat, color=pink, fruit=pear}",
            "{animal=dog, color=green, fruit=pear}",
            "{fruit=banana}",
            "{animal=cat, fruit=banana}",
        ]
    );

    let matrix = "{os: [linux, mac], rust: [stable, beta], include: [{os: linux, extra: yes}]}";

    assert_eq!(
        combinations(matrix, &[], &[]),
        [
            "{extra=yes, os=linux, rust=stable}",
            "{extra=yes, os=linux, rust=beta}",
            "{os=mac, rust=stable}",
            "{os=mac, rust=beta}",
        ]
    );
}

#[test]
fn exclude_removes_what_it_matches_before_include() {
    let matrix = "{os: [linux, mac], v: [1, 2], exclude: [{os: mac}, {os: linux, v: 1}, {x: 1}]}";
    assert_eq!(combinations(matrix, &[], &[]), ["{os=linux, v=2}"]);

    let matrix = "{os: [linux, mac], exclude: [{os: mac}], include: [{os: mac, v: 1}]}";
    assert_eq!(
        combinations(matrix, &[], &[]),
        ["{os=linux}", "{os=mac, v=1}"]
    );

    let matrix = "{cfg: [{os: linux, v: 1}, {os: mac, v: 1}], exclude: [{cfg: {os: mac}}]}";
    assert_eq!(combinations(matrix, &[], &[]), ["{cfg={os=linux, v=1}}"]);

    let matrix = "{os: [linux], exclude: [{os: linux}]}";
    assert_eq!(combinations(matrix, &[], &[]), [""; 0]);
}

#[test]
fn matrices_without_combinations_run_once() {
    for matrix in ["{}", "{os: []}", "{include: []}", "${{ fromJSON(x) }}"] {
        assert_eq!(combinations(matrix, &[], &[]), ["{}"], "{matrix}");
    }

    let matrix = "{include: [{os: linux}, {os: mac, list: [a, b]}]}";
    assert_eq!(
        combinations(matrix, &[], &[]),
        ["{os=linux}", "{list=[a, b], os=mac}"]
    );
}

#[test]
fn matrix_variables_are_ignored_and_filtered() {
    let matrix = "{os: [linux, mac], v: [1, 2], include: [{os: mac, x: y}, {v: 3}]}";

    assert_eq!(
        combinations(matrix, &["os"], &[]),
        ["{v=1, x=y}", "{v=2, x=y}", "{v=3}"]
    );

    assert_eq!(
        combinations(matrix, &[], &[("os", "mac"), ("v", "1"), ("v", "3")]),
        ["{os=mac, v=1, x=y}"]
    );

    assert_eq!(combinations(matrix, &[], &[("os", "other")]), [""; 0]);
    assert_eq!(combinations(matrix, &[], &[("other", "a")]).len(), 5);
    assert_eq!(combinations("{}", &[], &[("os", "linux")]), ["{}"]);
}

#[test]
fn what_filters_match_is_kept() {
    let src = "runs-on: a\nstrategy: {matrix: {os: [linux, mac], v: [3.10], x: [y]}}\n";
    let filter = [("os", "mac"), ("os", "typo"), ("v", "3.10"), ("no", "a")];
    let job = job_with(src, &[], &filter).unwrap();

    let pairs = |pairs: &[(&str, &str)]| {
        let pairs = pairs.iter();
        let pairs = pairs.map(|&(key, value)| (key.to_owned(), value.to_owned()));
        pairs.collect::<BTreeSet<_>>()
    };

    assert_eq!(job.matrices().count(), 1);
    assert_eq!(job.filtered.removed, 1);
    assert_eq!(job.filtered.matched, pairs(&[("os", "mac"), ("v", "3.10")]));
    assert_eq!(
        job.filtered.values,
        pairs(&[("os", "linux"), ("os", "mac"), ("v", "3.1")])
    );
}

#[test]
fn matrix_values_are_read_by_expressions() {
    let job = job("
runs-on: ${{ matrix.cfg.os }}
name: ${{ matrix.cfg.rust }} ${{ matrix.cfg.deep.er }}${{ matrix.cfg.none }}
strategy:
  matrix:
    cfg:
      - {rust: stable, os: [self-hosted, linux], deep: {er: 1}, none: null}
      - {rust: beta, os: windows-latest}
steps: []
")
    .unwrap();

    let found = job.steps().iter().map(|(_, steps)| {
        let name = steps.name.as_ref().unwrap();
        (name.to_string(), steps.runs_on.to_string())
    });

    assert_eq!(
        found.collect::<Vec<_>>(),
        [
            ("stable 1".to_owned(), "self-hosted, linux".to_owned()),
            ("beta ".to_owned(), "windows-latest".to_owned()),
        ]
    );
}

#[test]
fn lists_in_a_matrix_are_arrays() {
    let value = |value: &str| MatrixValue::from(Scalar::Text(RString::from(value)));
    let doc = nondestructive::yaml::from_slice("a").unwrap();

    let mut matrix = Matrix::new();
    let list = MatrixValue::List(vec![value("a"), value("bc")]);
    matrix.insert("list", list, doc.as_ref().id());
    let tree = Tree::new().with_matrix(&matrix);

    // A tree which is merged into another one keeps them.
    for tree in [&tree, &Tree::new().with_extended(&tree)] {
        let eval = Eval::new(tree);
        let expected = || Ok(Expr::Array(["a".into(), "bc".into()].into()));
        assert_eq!(eval.expr("matrix.list"), expected());
        assert_eq!(eval.expr("matrix.list.*"), expected());

        for (needle, expected) in [("bc", true), ("b", false)] {
            let source = format!("contains(matrix.list, '{needle}')");
            assert_eq!(eval.test(&source), Ok(expected));
        }
    }

    // Also those with a single item, or none.
    let mut matrix = Matrix::new();
    let list = MatrixValue::List(vec![value("abc")]);
    matrix.insert("one", list, doc.as_ref().id());
    matrix.insert("none", MatrixValue::List(Vec::new()), doc.as_ref().id());
    let tree = Tree::new().with_matrix(&matrix);

    assert_texts(
        &tree,
        &[
            ("contains(matrix.one, 'a')", "false"),
            ("contains(matrix.one, 'ABC')", "true"),
            ("contains(matrix.one[0], 'a')", "true"),
            ("join(matrix.one)", "abc"),
            ("toJSON(matrix.one)", "[\n  \"abc\"\n]"),
            ("contains(matrix.none, '')", "false"),
            ("toJSON(matrix.none)", "[]"),
            ("matrix.one[1]", ""),
        ],
    );
}

/// Check what expressions are as text.
#[track_caller]
fn assert_texts(tree: &Tree, cases: &[(&str, &str)]) {
    let eval = Eval::new(tree);

    for &(source, expected) in cases {
        let value = eval
            .expr(source)
            .unwrap_or_else(|e| panic!("{source}: {e}"));
        assert_eq!(value.to_text().to_exposed(), expected, "{source}");
    }
}

fn context() -> Tree {
    let mut tree = Tree::new();
    tree.insert(["github", "ref"], "refs/heads/main");
    tree.insert(["github", "token"], RString::redacted("a\"b").unwrap());
    tree.insert(["steps", "x", "outcome"], "failure");
    tree.insert(["steps", "x", "outputs", "a-b"], "1");
    tree.insert(["steps", "y", "outputs", "a-b"], "2");
    tree.insert(["env", "KEY"], "ref");
    tree
}

#[test]
fn conditions_hold_like_on_github() {
    let tree = context();
    let eval = Eval::new(&tree);

    for (condition, expected) in [
        // Precedence.
        ("true || false && false", true),
        ("false && false || true", true),
        ("false && true == false", false),
        ("true == 1 < 2", true),
        ("1 < 2 == true", true),
        ("(true || false) && false", false),
        ("!cancelled() && false", false),
        ("!cancelled() && steps.x.outcome == 'success'", false),
        ("!false == true", true),
        ("!true || true", true),
        ("!(true || true)", false),
        ("!!steps.x.outcome", true),
        // Text ignores case.
        ("'ABC' == 'abc'", true),
        ("'ABC' != 'abc'", false),
        ("'a' < 'B'", true),
        ("'\u{e9}' == '\u{c9}'", true),
        ("contains('ABC', 'b')", true),
        ("startsWith('ABC', 'ab')", true),
        ("endsWith('ABC', 'bc')", true),
        ("endsWith('ABC', 'ab')", false),
        // Values of different types are compared as numbers.
        ("'1' == 1", true),
        ("' 1.50 ' == 1.5", true),
        ("'0x10' == 16", true),
        ("'1' == '1.0'", false),
        ("'' == 0", true),
        ("'2' > 1", true),
        ("'foo' != 0", true),
        ("'foo' == 0", false),
        ("'true' == true", false),
        ("'inf' == Infinity", false),
        ("NaN != NaN", true),
        ("github.none == ''", true),
        ("github.none != 'a'", true),
        ("null <= null", true),
        ("null < null", false),
        // Functions.
        ("always()", true),
        ("ALWAYS() && Contains('ab', 'B')", true),
        ("success ()", true),
        ("failure()", false),
        ("contains(10, 1)", true),
        ("contains(fromJSON('[1, 2]'), '2')", true),
        ("contains(fromJSON('[12]'), 2)", false),
        ("contains(github.event.labels.*.name, 'bug')", false),
        ("startsWith(github.none, 'a')", false),
        // Lists and mappings hold, but aren't equal to anything.
        ("fromJSON('[]')", true),
        ("fromJSON('{}')", true),
        ("fromJSON('[]') == ''", false),
        ("fromJSON('[]') != ''", true),
    ] {
        assert_eq!(eval.test(condition), Ok(expected), "{condition}");
    }
}

#[test]
fn operators_give_an_operand() {
    assert_texts(
        &context(),
        &[
            ("'' && 'a'", ""),
            ("0 && 'a'", "0"),
            ("false && 'a'", "false"),
            ("'a' && 'b'", "b"),
            ("'' || 0", "0"),
            ("'a' || 'b'", "a"),
            // What isn't needed isn't evaluated.
            ("false && fromJSON('')", "false"),
            ("'a' || fromJSON('')", "a"),
        ],
    );
}

#[test]
fn literals_are_read_like_on_github() {
    assert_texts(
        &Tree::new(),
        &[
            ("'it''s'", "it's"),
            ("''''", "'"),
            ("''", ""),
            (r"'a\nb\'", r"a\nb\"),
            ("711", "711"),
            ("-9.2", "-9.2"),
            ("+1", "1"),
            (".5", "0.5"),
            ("0xff", "255"),
            ("0o17", "15"),
            ("-2.99e-2", "-0.0299"),
            ("1e+20", "1E+20"),
            ("-Infinity", "-Infinity"),
        ],
    );

    let error = Eval::empty().expr("0xfg").unwrap_err();
    assert_eq!(error.to_string(), "Evaluation error: Bad number: `0xfg`");
}

#[test]
fn values_are_indexed() {
    assert_texts(
        &context(),
        &[
            ("github['ref']", "refs/heads/main"),
            ("github[ env.KEY ]", "refs/heads/main"),
            ("steps['x'].outputs['a-b']", "1"),
            ("steps.x['outputs'].a-b", "1"),
            ("join(steps.*.outputs.a-b)", "1,2"),
            ("join(steps[*].outputs['a-b'], '')", "12"),
            ("github['none']", ""),
            ("github.none.none['a']", ""),
            ("env.KEY.none", ""),
            ("fromJSON('[\"a\", \"b\"]')[1]", "b"),
            ("fromJSON('[\"a\"]')[1]", ""),
            ("fromJSON('[\"a\"]')[-1]", ""),
            ("fromJSON('[\"a\"]')['a']", ""),
            ("fromJSON('{\"a\": {\"b\": [1, 2]}}').a.b[1]", "2"),
            ("fromJSON('{\"true\": 1}').true", "1"),
            ("(github).ref", "refs/heads/main"),
            ("join(fromJSON('[{\"a\": 1}, {}, {\"a\": 2}]').*.a)", "1,2"),
        ],
    );

    for source in ["github[", "github['ref'", "github[]", "github.", "'a'['b']"] {
        assert!(Eval::empty().expr(source).is_err(), "{source}");
    }
}

#[test]
fn functions_give_text_like_on_github() {
    let tree = context();

    assert_texts(
        &tree,
        &[
            ("format('Hello {0} {1} {0}', 'a', 2)", "Hello a 2 a"),
            ("format('{{Hello {0}!}}', 'a')", "{Hello a!}"),
            ("format('{{{0}}}', null)", "{}"),
            ("format('{0}', fromJSON('[]'))", "Array"),
            ("format('plain')", "plain"),
            (
                "join(fromJSON('[\"a\", 1, true, null]'), ', ')",
                "a, 1, true, ",
            ),
            ("join(fromJSON('[1, 2]'))", "1,2"),
            ("join('a', 'b')", "a"),
            ("join(fromJSON('{\"a\": 1}'))", ""),
            ("toJSON(github.none)", "null"),
            ("toJSON('a\"\n')", r#""a\"\n""#),
            ("toJSON(1.50)", "1.5"),
            ("toJSON(fromJSON('{}'))", "{}"),
            (
                "toJSON(fromJSON('{\"a\": [1, []], \"b\": {\"c\": false}}'))",
                "{\n  \"a\": [\n    1,\n    []\n  ],\n  \"b\": {\n    \"c\": false\n  }\n}",
            ),
            (
                "toJSON(steps.x)",
                "{\n  \"outcome\": \"failure\",\n  \"outputs\": {\n    \"a-b\": \"1\"\n  }\n}",
            ),
            ("fromJSON(toJSON(github)).token", "a\"b"),
        ],
    );

    let eval = Eval::new(&tree);

    for (source, expected) in [
        (
            "format('{0} {1}', 'a')",
            "Missing argument for `{1}` in `{0} {1}`",
        ),
        ("format('{a}', 'a')", "Bad format string `{a}`"),
        ("format('}', 'a')", "Bad format string `}`"),
        ("format('{', 'a')", "Bad format string `{`"),
        ("always(1)", "Expected no arguments"),
        ("endsWith('a')", "Expected two arguments"),
        ("nothing()", "Missing function `nothing`"),
        (
            "hashFiles('a')",
            "`hashFiles` needs the files of a repository",
        ),
    ] {
        let error = eval.expr(source).unwrap_err();
        let expected = format!("Evaluation error: {expected}: `{source}`");
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn functions_keep_secrets_redacted() {
    let tree = context();
    let eval = Eval::new(&tree);

    for (source, expected) in [
        ("format('a {0}', github.token)", "a ***"),
        ("join(github.*, ' ')", "refs/heads/main ***"),
        ("toJSON(github.token)", "\"***\""),
        ("github.token || 'a'", "***"),
    ] {
        let value = eval.expr(source).unwrap();
        assert_eq!(value.to_text().to_string(), expected);
    }
}

#[test]
fn files_of_the_workspace_are_hashed() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), "a").unwrap();

    let mut tree = Tree::new();
    tree.insert(["github", "workspace"], "/mnt/c/repo");
    tree.set_workspace(dir.path());

    let hash = "bf5d3affb73efd2ec6c36ad3112dd933efed63c4e1cbffcfa88e2759c144f2d8";

    assert_texts(
        &tree,
        &[
            ("hashFiles('a')", hash),
            ("hashfiles('*', '!b')", hash),
            ("hashFiles(format('{0}/a', github.workspace))", hash),
            ("hashFiles('b')", ""),
        ],
    );

    let error = Eval::new(&tree).expr("hashFiles('../a')").unwrap_err();
    assert!(error.to_string().contains("no `.` or `..`"), "{error}");
}

#[test]
fn expressions_end_outside_of_strings() {
    let eval = Eval::empty();

    for (source, expected) in [
        ("a ${{ format('{0}}}', 1) }} b", "a 1} b"),
        ("${{ '}}' }}${{ '''}}' }}", "}}'}}"),
        ("${{ fromJSON('[1, 2]') }}", "Array"),
        ("${{ 1.10 }}", "1.1"),
    ] {
        assert_eq!(eval.eval(source).unwrap().to_exposed(), expected);
    }

    assert!(eval.eval("${{ 'a }}").is_err());
}

#[test]
fn matrix_values_keep_their_type() {
    // Written as YAML, given by an expression for each, and all at once.
    let of_expressions = r#"
    flag: ["${{ fromJSON('false') }}"]
    n: ["${{ fromJSON('1') }}"]
    v: ["${{ fromJSON('3.10') }}"]
    none: ["${{ fromJSON('null') }}"]
    text: ["${{ 'false' }}"]
"#;

    let of_lists = r#"
    flag: "${{ fromJSON('[false]') }}"
    n: "${{ fromJSON('[1]') }}"
    v: "${{ fromJSON('[3.10]') }}"
    none: "${{ fromJSON('[null]') }}"
    text: "${{ fromJSON('[\"false\"]') }}"
"#;

    for matrix in [
        "{flag: [false], n: [1], v: [3.10], none: [~], text: ['false']}",
        "{include: [{flag: false, n: 1, v: 3.10, none: null, text: 'false'}]}",
        of_expressions,
        of_lists,
    ] {
        let src = format!("runs-on: a\nstrategy:\n  matrix: {matrix}\n");
        let job = job(&src).unwrap();
        let matrices = job.matrices().collect::<Vec<_>>();
        let [found] = matrices[..] else {
            panic!("expected one combination: {matrices:?}");
        };

        assert_eq!(
            found.display().to_string(),
            "{flag=false, n=1, none='', text=false, v=3.1}"
        );

        let tree = Tree::new().with_matrix(found);
        let eval = Eval::new(&tree);

        for (condition, expected) in [
            ("matrix.flag", false),
            ("${{ matrix.flag }}", false),
            ("${{ !matrix.flag }}", true),
            ("matrix.flag == false", true),
            ("matrix.flag == 'false'", false),
            ("matrix.n == 1", true),
            ("matrix.n == '1'", true),
            ("matrix.v == 3.1", true),
            ("matrix.none", false),
            ("matrix.none == ''", true),
            ("matrix.text", true),
            ("matrix.text == 'false'", true),
            ("matrix.text == false", false),
        ] {
            assert_eq!(eval.test(condition), Ok(expected), "{matrix}: {condition}");
        }

        assert_texts(
            &tree,
            &[
                (
                    "toJSON(matrix)",
                    "{\n  \"flag\": false,\n  \"n\": 1,\n  \"none\": null,\n  \
                     \"text\": \"false\",\n  \"v\": 3.1\n}",
                ),
                (
                    "format('{0} {1} {2} {3}', matrix.flag, matrix.n, matrix.v, matrix.none)",
                    "false 1 3.1 ",
                ),
            ],
        );
    }
}

#[test]
fn matrix_values_which_some_combinations_lack_do_not_hold() {
    let job = job("
runs-on: a
strategy:
  matrix:
    os: [linux, mac]
    include: [{os: mac, experimental: true}]
")
    .unwrap();

    let holds = job.matrices().map(|matrix| {
        let tree = Tree::new().with_matrix(matrix);
        let test = |source: &str| Eval::new(&tree).test(source).unwrap();
        (test("matrix.experimental"), test("!matrix.experimental"))
    });

    assert_eq!(holds.collect::<Vec<_>>(), [(false, true), (true, false)]);
}

#[test]
fn matrix_values_match_as_they_are_shown() {
    let matrix = "{flag: [true, false], n: [1, 2], exclude: [{flag: true}, {n: '2'}]}";
    assert_eq!(combinations(matrix, &[], &[]), ["{flag=false, n=1}"]);

    let matrix = "{v: [3.10, 3.2], include: [{v: 3.1, x: a}]}";
    assert_eq!(combinations(matrix, &[], &[]), ["{v=3.1, x=a}", "{v=3.2}"]);

    let matrix = "{flag: [true, false], n: [1, 2], v: [3.10]}";
    let expected = ["{flag=false, n=1, v=3.1}"];

    for v in ["3.1", "3.10"] {
        let filter = [("flag", "false"), ("n", "1"), ("v", v)];
        assert_eq!(combinations(matrix, &[], &filter), expected, "{v}");
    }

    assert_eq!(combinations(matrix, &[], &[("v", "3.100")]), [""; 0]);
}

#[test]
fn matrix_variables_come_from_json() {
    let values = r#"["a", 1, ["b"], {"c": "d"}]"#;
    let matrix = format!(
        "{{v: \"${{{{ fromJSON('{}') }}}}\"}}",
        values.replace('"', "\\\"")
    );

    assert_eq!(
        combinations(&matrix, &[], &[]),
        ["{v=a}", "{v=1}", "{v=[b]}", "{v={c=d}}"]
    );
}

#[test]
fn runs_on_takes_every_form() {
    for (runs_on, group, labels) in [
        ("ubuntu-latest", None, &["ubuntu-latest"][..]),
        ("[self-hosted, linux]", None, &["self-hosted", "linux"]),
        ("\n- self-hosted\n- linux", None, &["self-hosted", "linux"]),
        ("{group: big}", Some("big"), &[]),
        ("{group: big, labels: gpu}", Some("big"), &["gpu"]),
        ("{labels: [gpu, linux]}", None, &["gpu", "linux"]),
        (
            "${{ fromJSON('[\"self-hosted\", \"linux\"]') }}",
            None,
            &["self-hosted", "linux"],
        ),
        ("${{ 'ubuntu' }}-${{ 'latest' }}", None, &["ubuntu-latest"]),
        ("[\"${{ 'linux' }}\"]", None, &["linux"]),
    ] {
        let job = job(&format!("runs-on: {runs_on}\nsteps: []\n")).unwrap();
        let [(_, steps)] = job.steps() else {
            panic!("{runs_on}: expected one matrix");
        };

        let found = steps.runs_on.labels.iter().map(|label| label.to_string());
        assert_eq!(found.collect::<Vec<_>>(), labels, "{runs_on}");

        let found = steps.runs_on.group.as_ref().map(|group| group.to_string());
        assert_eq!(found.as_deref(), group, "{runs_on}");
    }

    for src in ["steps: []\n", "runs-on:\nsteps: []\n"] {
        let error = job(src).err().unwrap();
        assert_eq!(error.display_chain().to_string(), "Missing runs-on");
    }
}

#[test]
fn reusable_workflow_has_no_steps() {
    let job = job(
        "uses: owner/repo/.github/workflows/x.yml@v1\nstrategy: {matrix: {os: [a, b]}}\nwith: {os: '${{ matrix.os }}'}\n",
    )
    .unwrap();

    let JobKind::Reusable { uses, .. } = &job.kind else {
        panic!("expected a reusable workflow");
    };

    assert_eq!(uses, "owner/repo/.github/workflows/x.yml@v1");
    assert!(job.steps().is_empty());
    assert_eq!(job.matrices().count(), 2);
    assert!(job.has_matrix());
}

#[test]
fn condition_which_is_a_boolean() {
    let src = "steps:\n  - if: false\n    run: a\n  - if: true\n    run: b\n  - run: c\n";
    let doc = nondestructive::yaml::from_slice(src).unwrap();
    let mapping = doc.as_ref().as_mapping().unwrap();
    let (steps, _, _) = load_steps(&mapping, &RunDefaults::default(), Eval::empty()).unwrap();
    let conditions = steps.iter().map(|step| step.condition.as_deref());

    assert_eq!(
        conditions.collect::<Vec<_>>(),
        [Some("false"), Some("true"), None]
    );
}

/// Load the only step of a job.
fn load_step(step: &str) -> Result<Rc<Step>> {
    let src = format!("steps:\n  - {step}\n");
    let doc = nondestructive::yaml::from_slice(src).context(Message::ActionExpectedMapping)?;
    let mapping = doc
        .as_ref()
        .as_mapping()
        .context(Message::ActionExpectedMapping)?;
    let (steps, _, _) = load_steps(&mapping, &RunDefaults::default(), Eval::empty())?;
    steps
        .into_iter()
        .next()
        .context(Message::WorkflowStepIndex(0))
}

#[test]
fn values_which_are_not_strings_become_text() {
    let values = "{int: 20, float: 3.10, yes: true, no: False, null: null, empty: , \
                  quoted: '3.10', expr: '${{ a }}'}";

    let expected = [
        ("int", "20"),
        ("float", "3.1"),
        ("yes", "true"),
        ("no", "false"),
        ("null", ""),
        ("empty", ""),
        ("quoted", "3.10"),
        ("expr", "${{ a }}"),
    ];

    let expected = expected
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .into_iter()
        .collect::<BTreeMap<_, _>>();

    let step = load_step(&format!("{{env: {values}, with: {values}}}")).unwrap();
    assert_eq!(step.env, expected);
    assert_eq!(step.with, expected);

    let step = load_step("{name: 1, id: 2, run: true, shell: null}").unwrap();
    assert_eq!(step.name.as_deref(), Some("1"));
    assert_eq!(step.id.as_deref(), Some(RStr::new("2")));
    assert_eq!(step.run.as_deref(), Some("true"));
    assert_eq!(step.shell, None);
}

#[test]
fn env_of_a_job_becomes_text() {
    let src = "env: {CI: true, JOBS: 4, NONE: ~}\nsteps: []\n";
    let doc = nondestructive::yaml::from_slice(src).unwrap();
    let mapping = doc.as_ref().as_mapping().unwrap();
    let (_, _, tree) = load_steps(&mapping, &RunDefaults::default(), Eval::empty()).unwrap();

    assert_eq!(tree.get(["env", "CI"]), Some(RStr::new("true")));
    assert_eq!(tree.get(["env", "JOBS"]), Some(RStr::new("4")));
    assert_eq!(tree.get(["env", "NONE"]), Some(RStr::new("")));
}

#[test]
fn defaults_are_only_for_scripts() {
    let defaults = RunDefaults {
        shell: Some(String::from("sh")),
        working_directory: Some(String::from("dir")),
    };

    let src = "steps:\n  - run: a\n  - {run: b, shell: bash}\n  - uses: c\n";
    let doc = nondestructive::yaml::from_slice(src).unwrap();
    let mapping = doc.as_ref().as_mapping().unwrap();
    let (steps, _, _) = load_steps(&mapping, &defaults, Eval::empty()).unwrap();

    let found = steps
        .iter()
        .map(|step| (step.shell.as_deref(), step.working_directory.as_deref()));

    assert_eq!(
        found.collect::<Vec<_>>(),
        [
            (Some("sh"), Some("dir")),
            (Some("bash"), Some("dir")),
            (None, None),
        ]
    );
}

#[test]
fn defaults_which_cannot_be_read_are_reported() {
    let error = job("runs-on: a\ndefaults: {run: {shell: [a]}}\nsteps: []\n");

    assert_eq!(
        error.err().unwrap().display_chain().to_string(),
        ".defaults.run: .shell: Expected text, a number or a boolean, but found a list"
    );
}

#[test]
fn aliases_are_followed() {
    let step = load_step("{env: {A: &a 1, B: *a}}").unwrap();
    assert_eq!(step.env["B"], "1");
}

#[test]
fn values_which_cannot_be_text_are_reported() {
    for (step, expected) in [
        (
            "{env: {A: [1]}}",
            ".steps[0]: .env.A: Expected text, a number or a boolean, but found a list",
        ),
        (
            "{with: {a: {b: c}}}",
            ".steps[0]: .with.a: Expected text, a number or a boolean, but found a mapping",
        ),
        (
            "{run: [a]}",
            ".steps[0]: .run: Expected text, a number or a boolean, but found a list",
        ),
    ] {
        let error = load_step(step).unwrap_err();
        assert_eq!(error.display_chain().to_string(), expected);
    }
}

#[test]
fn numbers_are_formatted_like_github_does() {
    for (n, expected) in [
        (0.0, "0"),
        (-7.0, "-7"),
        (3.10, "3.1"),
        (0.1 + 0.2, "0.3"),
        (0.0001, "0.0001"),
        (0.000015, "1.5E-05"),
        (100.0, "100"),
        (123456789012345.0, "123456789012345"),
        (1e15, "1E+15"),
        (1234567890123456789.0, "1.23456789012346E+18"),
        (f64::NEG_INFINITY, "-Infinity"),
        (f64::NAN, "NaN"),
    ] {
        assert_eq!(number_to_text(n), expected);
    }
}

#[test]
fn evaluation_error_messages() {
    use super::eval::EvalErrorKind::*;

    let cases = [
        (Missing(Syntax::Ident), "Expected Ident"),
        (BadNumber, "Bad number"),
        (BadString("x".into()), "Bad string literal `x`"),
        (
            UnexpectedOperator(Syntax::Dot),
            "Token `Dot` is not a valid operator",
        ),
        (BadBoolean("x".into()), "Expected boolean"),
        (ExpectedOperator, "Expected an operator"),
        (ExpectedExpression, "Expected an expression"),
        (MissingFunction("x".into()), "Missing function `x`"),
        (Custom("x".into()), "x"),
    ];

    for (kind, expected) in cases {
        assert_eq!(kind.to_string(), expected);
        assert_eq!(EvalError::new(Span::new(0, 1), kind).to_string(), expected);
    }
}
