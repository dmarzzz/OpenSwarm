//! Pure validators are exactly the path replay contract without filesystem or world execution.
use openswarm_record::strict;

#[test]
fn input_bytes_reject_torn_duplicate_or_noncontiguous_evidence() {
    let valid = b"{\"k\":\"open\",\"seq\":1,\"t\":0}\n";
    assert_eq!(strict::inputs(valid).unwrap().len(), 1);
    for bad in [
        b"{\"k\":\"open\",\"seq\":1,\"t\":0}".as_slice(),
        b"{\"k\":\"open\",\"seq\":1,\"seq\":1,\"t\":0}\n",
        b"{\"k\":\"open\",\"seq\":2,\"t\":0}\n",
        b"{\"k\":\"open\",\"seq\":1,\"t\":0,\"argv\":[]}\n",
        b"{\"k\":\"act\",\"seq\":1,\"t\":0,\"agent\":\"agent-1\",\"body\":null}\n",
    ] {
        assert!(strict::inputs(bad).is_err());
    }
}
#[test]
fn event_bytes_keep_input_bound_and_shape_validation() {
    let raw = b"{\"actor\":\"arena\",\"data\":{},\"kind\":\"open\",\"n\":1,\"seq\":1,\"t\":0}\n";
    assert_eq!(strict::events(raw, 1).unwrap().len(), 1);
    assert!(strict::events(raw, 0).is_err());
    assert!(strict::events(
        b"{\"actor\":\"arena\",\"data\":{},\"kind\":\"open\",\"n\":2,\"seq\":1,\"t\":0}\n",
        1
    )
    .is_err());
    assert!(strict::events(
        b"{\"actor\":\"arena\",\"kind\":\"open\",\"n\":1,\"seq\":1,\"t\":0}\n",
        1
    )
    .is_err());
}
