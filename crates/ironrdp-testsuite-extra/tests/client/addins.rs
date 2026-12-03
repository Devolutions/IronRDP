use ironrdp_client::addins::resolve_optional_addin;

// oracle: mutant a resolve_optional_addin that appends the name to the OptionalAddIns key unchecked
#[test]
fn a_name_with_a_backslash_is_rejected() {
    // The name selects one subkey; a backslash would reach a different key.
    let error = resolve_optional_addin(r"..\AddIns\Evil").expect_err("must be rejected");
    assert!(error.to_string().contains("invalid add-in name"), "{error}");
}

// oracle: mutant a resolve_optional_addin whose error drops the name it could not find
#[test]
fn an_unregistered_name_is_reported() {
    let error = resolve_optional_addin("IronRdpTestAddInThatDoesNotExist").expect_err("must fail");
    assert!(
        error.to_string().contains("IronRdpTestAddInThatDoesNotExist"),
        "{error}"
    );
}
