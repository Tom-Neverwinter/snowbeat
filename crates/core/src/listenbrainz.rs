//! ListenBrainz (optional, off by default): plays queued offline and sent as listens with the user's own token
//! (listenbrainz.org/settings). Shares Last.fm's rules for what counts as a play.

use crate::lastfm::Pending;

pub const API: &str = "https://api.listenbrainz.org";

/// Checks a user token; the user name it belongs to.
pub fn validate(base: &str, token: &str) -> Result<String, String> {
    let mut res = crate::net::agent()
        .get(&format!("{base}/1/validate-token"))
        .header("Authorization", &format!("Token {token}"))
        .call()
        .map_err(|e| crate::net::error_text(&e))?;
    let body = res.body_mut().with_config().limit(1 << 16).read_to_string().map_err(|e| crate::net::error_text(&e))?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    match v["user_name"].as_str() {
        Some(u) if v["valid"].as_bool() == Some(true) => Ok(u.to_string()),
        _ => Err(v["message"].as_str().unwrap_or("token not accepted").to_string()),
    }
}

/// The submit-listens body for up to 100 plays (ListenBrainz's batch limit is far higher; this keeps requests small).
pub fn listens_json(items: &[Pending]) -> String {
    let payload: Vec<serde_json::Value> = items
        .iter()
        .take(100)
        .filter(|t| sendable(t))
        .map(|t| {
            let mut meta = serde_json::json!({
                "artist_name": clean(&t.artist),
                "track_name": clean(&t.title),
                "additional_info": {"media_player": "Snowbeat", "submission_client": "Snowbeat"},
            });
            if !t.album.is_empty() {
                meta["release_name"] = clean(&t.album).into();
            }
            if t.dur_s > 0 {
                meta["additional_info"]["duration_ms"] = (t.dur_s * 1000).into();
            }
            serde_json::json!({"listened_at": t.at, "track_metadata": meta})
        })
        .collect();
    let kind = if payload.len() == 1 { "single" } else { "import" };
    serde_json::json!({"listen_type": kind, "payload": payload}).to_string()
}

/// A multi-value ID3 tag keeps its NUL separators, and ListenBrainz refuses a string holding one.
fn clean(s: &str) -> String {
    s.trim_matches('\0').replace('\0', "; ")
}

/// ListenBrainz refuses a whole batch over one play without an artist or title; such plays are left out (and
/// still marked sent), or that batch would be retried forever with every later play stuck behind it.
fn sendable(t: &Pending) -> bool {
    !clean(&t.artist).trim().is_empty() && !clean(&t.title).trim().is_empty()
}

/// Sends plays as listens. One that ListenBrainz refuses is given up, or all later ones would wait behind it.
pub fn submit(base: &str, token: &str, items: &[Pending]) -> Result<(), String> {
    if !items.iter().take(100).any(sendable) {
        return Ok(());
    }
    let mut res = crate::net::agent()
        .post(&format!("{base}/1/submit-listens"))
        .header("Authorization", &format!("Token {token}"))
        .content_type("application/json")
        .send(listens_json(items))
        .map_err(|e| crate::net::error_text(&e))?;
    let status = res.status().as_u16();
    if status >= 400 {
        let body = res.body_mut().with_config().limit(1 << 16).read_to_string().unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v["error"].as_str().map(String::from));
        let msg = msg.unwrap_or(format!("HTTP {status}"));
        return match items {
            _ if status != 400 => Err(msg),
            [_] => {
                player_decode::log(&format!("ListenBrainz refused one: {msg}"));
                Ok(())
            }
            _ => items.iter().take(100).try_for_each(|t| submit(base, token, std::slice::from_ref(t))),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listens_json_has_the_fields_listenbrainz_wants() {
        let p = |album: &str, dur_s| Pending { id: 1, kind: "scrobble".into(), artist: "A".into(), title: "T".into(), album: album.into(), at: 1_700_000_000, dur_s };
        let one: serde_json::Value = serde_json::from_str(&listens_json(&[p("Al", 200)])).unwrap();
        assert_eq!(one["listen_type"], "single");
        let m = &one["payload"][0]["track_metadata"];
        assert_eq!((m["artist_name"].as_str(), m["track_name"].as_str(), m["release_name"].as_str()), (Some("A"), Some("T"), Some("Al")));
        assert_eq!(m["additional_info"]["duration_ms"], 200_000);
        assert_eq!(one["payload"][0]["listened_at"], 1_700_000_000);
        let two: serde_json::Value = serde_json::from_str(&listens_json(&[p("", 0), p("", 0)])).unwrap();
        assert_eq!(two["listen_type"], "import");
        assert!(two["payload"][0]["track_metadata"].get("release_name").is_none());
        // a multi-value artist's NULs become "; ", and a play with no artist is left out
        let mut multi = p("", 0);
        multi.artist = "A\0B\0".into();
        let mut nameless = p("", 0);
        nameless.artist = String::new();
        let v: serde_json::Value = serde_json::from_str(&listens_json(&[multi, nameless.clone()])).unwrap();
        assert_eq!(v["payload"].as_array().unwrap().len(), 1);
        assert_eq!(v["payload"][0]["track_metadata"]["artist_name"], "A; B");
        assert_eq!(submit("http://127.0.0.1:9", "t", &[nameless]), Ok(()), "nothing to send: no request");
    }
}
