//! The `server_status.license` payload. Scout has no paid tier, reads no key, and never expires.

/// The field shape is fixed by the architecture spec; the values are constant.
pub fn license_status() -> serde_json::Value {
    serde_json::json!({
        "tier": "free",
        "plan": null,
        "expiresAt": null,
        "offlineGraceDaysRemaining": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_shape_matches_reserved_contract() {
        let v = license_status();
        assert_eq!(v["tier"], "free");
        assert!(
            v["plan"].is_null()
                && v["expiresAt"].is_null()
                && v["offlineGraceDaysRemaining"].is_null()
        );
    }
}
