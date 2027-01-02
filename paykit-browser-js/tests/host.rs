//! The names in the objects that the host and this crate give each other, as the sources read and
//! write them, against the types of the npm package. Native only, as it reads the sources.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeSet;

/// The sources that read the host's objects or make one for it. `src/input` reads the others, and has
/// samples of them.
const SOURCES: [&str; 4] = [
    include_str!("../src/host/environment.rs"),
    include_str!("../src/host/homeserver.rs"),
    include_str!("../src/host/method.rs"),
    include_str!("../src/exports/enrollment.rs"),
];

const HOST: &str = include_str!("../../paykit-browser-npm/src/types/host.ts");
const INPUTS: &str = include_str!("../../paykit-browser-npm/src/types/inputs.ts");

/// The lines of `source` without its comments.
fn code(source: &str) -> impl Iterator<Item = &str> {
    let lines = source.lines().map(str::trim_start);
    lines.filter(|line| !["//", "/*", "*"].iter().any(|mark| line.starts_with(mark)))
}

/// Whether `text` is a name, and no path or sentence.
fn is_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The names between quotes in `source`.
fn quoted(source: &str) -> BTreeSet<&str> {
    let quoted = code(source).flat_map(|line| line.split('"').skip(1).step_by(2));
    quoted.filter(|text| is_name(text)).collect()
}

/// The members that the interfaces in the TypeScript `source` declare.
fn members(source: &str) -> BTreeSet<&str> {
    let names = code(source).flat_map(|line| {
        let values = line.split("readonly ").skip(1);
        let values = values.filter_map(|rest| rest.split_once(':').map(|(name, _)| name));
        let function = line.split_once('(').map(|(name, _)| name);
        values.chain(function)
    });
    let names = names.map(|name| name.trim_end_matches('?'));
    names.filter(|name| is_name(name)).collect()
}

#[test]
fn test_host_objects_have_the_names_of_the_npm_package() {
    let used: BTreeSet<&str> = SOURCES.iter().flat_map(|source| quoted(source)).collect();

    let (_, sign_in) = INPUTS.split_once("export interface AuthRequest {").unwrap();
    let (sign_in, _) = sign_in.split_once("\n}").unwrap();
    let typed = [quoted(HOST), members(HOST), members(sign_in)];
    // The members of an amount, and the arguments of the enrollment's calls.
    let others = ["asset", "value", "reference", "appId", "identity", "claim"];
    assert_eq!(used, typed.into_iter().flatten().chain(others).collect());
}
