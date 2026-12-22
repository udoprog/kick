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
            "release.yaml",
            "both.yaml",
            "both.yml",
            "README.md",
            "noext",
        ]
        .into_iter()
        .map(|name| dir.join(name)),
    );

    let expected = [
        ("both", "both.yml"),
        ("ci", "ci.yml"),
        ("release", "release.yaml"),
    ]
    .into_iter()
    .map(|(id, name)| (id.to_owned(), name.to_owned()))
    .collect::<BTreeMap<_, _>>();

    assert_eq!(files, expected);
}

#[test]
fn job_has_matrix_detection() {
    let parse = |src: &str| {
        let doc = nondestructive::yaml::from_slice(src).unwrap();
        let mapping = doc.as_ref().as_mapping().unwrap();
        build_job("build", mapping, &HashSet::new(), &[], Eval::empty()).unwrap()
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
    let doc = nondestructive::yaml::from_slice(src).unwrap();
    let mapping = doc.as_ref().as_mapping().unwrap();
    build_job("build", mapping, &HashSet::new(), &[], Eval::empty())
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
    let (steps, _, _) = load_steps(&mapping, Eval::empty()).unwrap();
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
    let (steps, _, _) = load_steps(&mapping, Eval::empty())?;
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
    let (_, _, tree) = load_steps(&mapping, Eval::empty()).unwrap();

    assert_eq!(tree.get(["env", "CI"]), [RStr::new("true")]);
    assert_eq!(tree.get(["env", "JOBS"]), [RStr::new("4")]);
    assert_eq!(tree.get(["env", "NONE"]), [RStr::new("")]);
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
