// HISTV: end-to-end compile-fail cases for the diagnostics in src/diag.rs, one
// per kind of abort. The expected text includes the `-->` location and the
// underline, so the span of each error is pinned as well as the message.
//
// These only test the fork when `gtk` resolves gtk3-macros to it, which the
// `[patch.crates-io]` entry in Cargo.toml arranges (trybuild2 copies it).

const CASES: &[(&str, &str, &str)] = &[
    (
        "call_site_no_template",
        "#[derive(gtk::CompositeTemplate)] struct W {}",
        r#"error: Missing 'template' attribute: derive(CompositeTemplate) requires #[template(...)] to specify 'file', 'resource', or 'string'
 --> call_site_no_template.rs:1:10
  |
1 | #[derive(gtk::CompositeTemplate)] struct W {}
  |          ^^^^^^^^^^^^^^^^^^^^^^
"#,
    ),
    (
        "call_site_not_a_struct",
        "#[derive(gtk::CompositeTemplate)] #[template(string = \"x\")] enum W { A }",
        r#"error: derive(CompositeTemplate) only supports structs
 --> call_site_not_a_struct.rs:1:10
  |
1 | #[derive(gtk::CompositeTemplate)] #[template(string = "x")] enum W { A }
  |          ^^^^^^^^^^^^^^^^^^^^^^
"#,
    ),
    (
        "span_repeated_argument",
        "#[derive(gtk::CompositeTemplate)]\n#[template(string = \"x\")]\nstruct W {\n    #[template_child(id = \"a\", id = \"b\")]\n    a: gtk::subclass::prelude::TemplateChild<gtk::Label>,\n}",
        r#"error: two instances of the same attribute argument, each argument must be specified only once
 --> span_repeated_argument.rs:4:5
  |
4 |     #[template_child(id = "a", id = "b")]
  |     ^
"#,
    ),
];

#[test]
fn aborts_are_reported_at_the_right_place() {
    let t = trybuild2::TestCases::new();
    for (name, source, expected) in CASES {
        t.compile_fail_inline_check_sub(name, &format!("{source}\nfn main() {{}}"), expected);
    }
}
