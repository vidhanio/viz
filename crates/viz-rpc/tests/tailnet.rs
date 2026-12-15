//! Tailnet admission policy over the public identity API.

use proptest::prelude::*;
use serde_json::json;
use viz_rpc::tailnet::{Refusal, TailnetIdentity};

fn identity(node: u64, user: u64, tags: Option<&[String]>) -> TailnetIdentity {
    serde_json::from_value(json!({"ID": node, "User": user, "Tags": tags}))
        .expect("a tailnet identity with non-zero IDs")
}

proptest! {
    #[test]
    fn only_distinct_untagged_nodes_of_one_user(
        node in 1u64..5,
        own_node in 1u64..5,
        user in 1u64..5,
        own_user in 1u64..5,
        tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
        own_tags in proptest::option::of(proptest::collection::vec("tag:[a-z]+", 0..3)),
    ) {
        let tagged = |tags: &Option<Vec<String>>| {
            tags.as_ref().is_some_and(|tags| !tags.is_empty())
        };
        let expected = if node == own_node {
            Err(Refusal::SameNode)
        } else if tagged(&tags) || tagged(&own_tags) {
            Err(Refusal::Tagged)
        } else if user != own_user {
            Err(Refusal::OtherUser)
        } else {
            Ok(())
        };
        let peer = identity(node, user, tags.as_deref());
        let own = identity(own_node, own_user, own_tags.as_deref());
        prop_assert_eq!(peer.admit(&own), expected);
    }
}
