use super::*;

// These run their commands through `sh`: see `run/tests.rs`.
#[cfg(unix)]
mod workflow;

#[test]
fn the_description_comes_from_the_arguments_or_else_from_the_pipe() {
    let both = Described::from(" count lines ", Some(b"a\nb\n".to_vec())).unwrap();
    assert_eq!(both.request, "count lines");
    assert_eq!(both.attached.as_deref(), Some(&b"a\nb\n"[..]));

    let piped_only = Described::from("", Some(b" list files \n".to_vec())).unwrap();
    assert_eq!(piped_only.request, "list files");
    assert_eq!(piped_only.attached, None);

    let blank_pipe = Described::from("list files", Some(b" \n".to_vec())).unwrap();
    assert_eq!(blank_pipe.attached, None);

    let nothing = Described::from("  ", Some(Vec::new())).unwrap_err();
    assert_eq!(nothing.exit_code(), 2);
    assert_eq!(nothing.message(), "no description given");
}
