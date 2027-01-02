//! The names in the objects that the host gives this crate, as the sources read them, against the types of
//! the npm package. Native only, as it reads the sources.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeSet;

/// The sources that read the host's objects. `src/input` reads the others, and has samples of them.
const SOURCES: [&str; 4] = [
    include_str!("../src/host/environment.rs"),
    include_str!("../src/host/homeserver.rs"),
    include_str!("../src/host/method.rs"),
    include_str!("../src/exports/enrollment.rs"),
];

const HOST: &str = include_str!("../../paykit-browser-npm/src/types/host.ts");
const INPUTS: &str = include_str!("../../paykit-browser-npm/src/types/inputs.ts");

/// The types in `HOST` of what this crate gives the host, which has samples of them.
const GIVEN: [&str; 5] = [
    "PaidFor",
    "MethodPayment",
    "MethodProof",
    "EndpointSource",
    "EndpointCandidate",
];

/// The declarations in the TypeScript `source` but those of [`GIVEN`].
fn read_from_host(source: &str) -> Vec<&str> {
    let (given, read): (Vec<_>, Vec<_>) = source.split("\nexport ").partition(|declaration| {
        let name = declaration.split(' ').nth(1);
        name.is_some_and(|name| GIVEN.contains(&name))
    });
    assert_eq!(given.len(), GIVEN.len());
    read
}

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
    let host = read_from_host(HOST);
    let host = host
        .into_iter()
        .flat_map(|read| quoted(read).into_iter().chain(members(read)));
    // The members of an amount, the arguments of the enrollment's calls, and what a wrong amount or ID
    // is called, which no error shows.
    let others = [
        "asset",
        "value",
        "reference",
        "appId",
        "identity",
        "claim",
        "amount",
        "id",
    ];
    assert_eq!(used, host.chain(members(sign_in)).chain(others).collect());
}
