//! The crypto features only add something. Cargo switches on what any crate asks for,
//! and that must not change what the others get.

use moqt::transport::quinn::default_provider;
use moqt::transport::quinn::rustls::NamedGroup;

fn has_group(wanted: NamedGroup) -> bool {
    let provider = default_provider();
    provider
        .kx_groups
        .iter()
        .any(|group| group.name() == wanted)
}

#[test]
fn there_is_a_provider() {
    assert!(has_group(NamedGroup::X25519));
}

/// `ring` cannot do this one. It is not the default if `aws-lc-rs` is there too.
#[test]
fn aws_lc_rs_is_the_default_if_it_is_there() {
    let is_aws_lc_rs = has_group(NamedGroup::X25519MLKEM768);
    assert_eq!(is_aws_lc_rs, cfg!(feature = "crypto-aws-lc-rs"));
}
