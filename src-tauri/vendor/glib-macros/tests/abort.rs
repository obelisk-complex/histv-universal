// HISTV: end-to-end compile-fail cases for the diagnostics in src/diag.rs, one
// per kind of abort. The expected text includes the `-->` location and the
// underline, so the span of each error is pinned as well as the message.
//
// These only test the fork when `glib` resolves glib-macros to it, which the
// `[patch.crates-io]` entry in Cargo.toml arranges (trybuild2 copies it).

const CASES: &[(&str, &str, &str)] = &[
    (
        "call_site_enum",
        "#[derive(glib::Enum)] struct S;",
        r#"error: #[derive(glib::Enum)] only supports enums
 --> call_site_enum.rs:1:10
  |
1 | #[derive(glib::Enum)] struct S;
  |          ^^^^^^^^^^
"#,
    ),
    (
        "call_site_flags",
        "#[glib::flags(name = \"F\")] struct F;",
        r#"error: #[glib::flags] only supports enums
 --> call_site_flags.rs:1:1
  |
1 | #[glib::flags(name = "F")] struct F;
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^
"#,
    ),
    (
        "call_site_object_subclass",
        "#[glib::object_subclass] struct S;",
        r#"error: This macro should be used on `impl` block for `glib::ObjectSubclass` trait
 --> call_site_object_subclass.rs:1:1
  |
1 | #[glib::object_subclass] struct S;
  | ^^^^^^^^^^^^^^^^^^^^^^^^
"#,
    ),
    (
        "call_site_boxed",
        "#[derive(Clone, glib::Boxed)] struct S;",
        r#"error: #[derive(glib::Boxed)] requires #[boxed_type(name = "BoxedTypeName")]
 --> call_site_boxed.rs:1:17
  |
1 | #[derive(Clone, glib::Boxed)] struct S;
  |                 ^^^^^^^^^^^
"#,
    ),
    (
        "tokens_variant_enum",
        "#[derive(glib::Variant)] #[variant_enum(foo)] enum E { A }",
        r#"error: unknown type in #[variant_enum] attribute
 --> tokens_variant_enum.rs:1:41
  |
1 | #[derive(glib::Variant)] #[variant_enum(foo)] enum E { A }
  |                                         ^^^
"#,
    ),
    (
        "tokens_closure_async",
        "fn main() { let _ = glib::closure!(async || {}); }",
        r#"error: Async closure not allowed
 --> tokens_closure_async.rs:1:36
  |
1 | fn main() { let _ = glib::closure!(async || {}); }
  |                                    ^^^^^^^^^^^
"#,
    ),
    (
        "tokens_closure_keyword",
        "fn main() { let v = 1; let _ = glib::closure!(@yolo v => move || {}); }",
        r#"error: Unknown keyword `yolo`, only `watch`, `weak-allow-none`, `to-owned` and `strong` are allowed
 --> tokens_closure_keyword.rs:1:48
  |
1 | fn main() { let v = 1; let _ = glib::closure!(@yolo v => move || {}); }
  |                                                ^^^^
"#,
    ),
    (
        "span_closure_self_field",
        "fn main() { let _ = glib::closure!(@strong self.v => move || {}); }",
        r#"error: `self.v`: Field accesses are not allowed as is, you must rename it!
 --> span_closure_self_field.rs:1:44
  |
1 | fn main() { let _ = glib::closure!(@strong self.v => move || {}); }
  |                                            ^^^^
"#,
    ),
    (
        "span_closure_note",
        "fn main() { let a = 1; let b = 2; let _ = glib::closure!(@watch a, @watch b => move || {}); }",
        r#"error: Only one `@watch` capture is allowed per closure

         = note: Previous `@watch` found here

 --> span_closure_note.rs:1:68
  |
1 | fn main() { let a = 1; let b = 2; let _ = glib::closure!(@watch a, @watch b => move || {}); }
  |                                                                    ^
"#,
    ),
];

#[test]
fn aborts_are_reported_at_the_right_place() {
    let t = trybuild2::TestCases::new();
    for (name, source, expected) in CASES {
        let code = if source.starts_with("fn main") {
            source.to_string()
        } else {
            format!("{source}\nfn main() {{}}")
        };
        t.compile_fail_inline_check_sub(name, &code, expected);
    }
}
