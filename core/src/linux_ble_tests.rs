use super::*;

#[test]
fn peer_token_round_trips_address_with_and_without_instance_suffix() {
    let addr = Address::new([0x70, 0x5e, 0x2d, 0x72, 0x84, 0x98]);
    let token = peer_token_for_characteristic(addr, 42);
    assert_eq!(token, "70:5E:2D:72:84:98.42");
    assert_eq!(parse_peer_token_address(&token), Some(addr));
    assert_eq!(parse_peer_token_address("70:5E:2D:72:84:98"), Some(addr));
    assert_eq!(parse_peer_token_address("not-an-address"), None);
}

#[test]
fn discovery_book_retries_with_backoff_and_reprobes_after_invalidation() {
    let addr = Address::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
    let t0 = Instant::now();
    let mut book = DiscoveryBook::new();

    assert!(book.begin(addr, t0));
    assert!(!book.begin(addr, t0));
    book.fail(addr, t0);
    assert!(!book.begin(addr, t0 + Duration::from_millis(500)));
    assert!(book.begin(addr, t0 + INITIAL_RETRY_BACKOFF));
    assert!(book.complete(addr));
    assert!(!book.begin(addr, t0 + Duration::from_secs(60)));

    let t_drop = t0 + Duration::from_secs(61);
    book.invalidate(addr, REDISCOVERY_COOLDOWN, t_drop);
    assert!(!book.begin(addr, t_drop + Duration::from_secs(1)));
    assert!(book.begin(addr, t_drop + REDISCOVERY_COOLDOWN));
}
