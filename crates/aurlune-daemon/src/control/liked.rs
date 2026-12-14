//! `likes.list` and `likes.play`: the shell menu's list of likes and
//! "play from here, then carry on down the list".

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;

use aurlune_core::catalogue::tracks;
use aurlune_core::protocol::{ClientKind, Response, Track};

use super::{
    AppState, player_error_response, queue_add, queue_clear, queue_error_response, state_response,
    tracks_error_response,
};

/// `likes.list`: every liked track, newest like first, in Yandex's own
/// order (`SyncRunner::liked_tracks`), as `{tracks, live: true}`. When
/// Yandex cannot be reached it answers from the catalogue alone, most
/// recently seen like first, with `live: false`. A live answer also starts
/// fetching, in the background, covers the cache does not have yet, so
/// the next list shows them.
pub(super) async fn likes_list_response(id: u64, state: &Arc<AppState>) -> Response {
    let (rows, live) = match state.sync_runner.liked_tracks().await {
        Ok(rows) => (rows, true),
        Err(error) => {
            tracing::warn!(%error, "likes.list: Yandex unreachable, answering from the catalogue");
            match tracks::liked(&state.pool).await {
                Ok(rows) => (rows, false),
                Err(error) => return tracks_error_response(id, "likes.list", error),
            }
        }
    };
    *state.likes_order.lock().await = rows.iter().map(|row| row.id).collect();
    let tracks: Vec<Track> = rows
        .iter()
        .map(|row| state.player.protocol_track(row))
        .collect();
    if live && !state.covers_running.swap(true, Ordering::AcqRel) {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let cached = state.sync_runner.cache_missing_covers(&rows).await;
            if cached > 0 {
                tracing::info!(cached, "cached covers of liked tracks");
            }
            state.covers_running.store(false, Ordering::Release);
        });
    }
    Response::ok(id, json!({ "tracks": tracks, "live": live }))
}

/// `likes.play {track_id}`: plays `track_id` and replaces the queue with
/// the likes after it, in the order the last `likes.list` gave (the
/// catalogue's order before any). Likes without a file stay out of the
/// queue (data-model.md: a track with no file never enters it); the picked
/// track itself streams when it has none.
pub(super) async fn likes_play_response(
    id: u64,
    track_id: i64,
    client: &ClientKind,
    state: &Arc<AppState>,
) -> Response {
    let catalogue = match tracks::liked(&state.pool).await {
        Ok(rows) => rows,
        Err(error) => return tracks_error_response(id, "likes.play", error),
    };
    let listed = state.likes_order.lock().await.clone();
    let order: Vec<i64> = if listed.contains(&track_id) {
        listed
    } else {
        catalogue.iter().map(|row| row.id).collect()
    };
    let with_file: HashSet<i64> = catalogue
        .iter()
        .filter(|row| row.file_path.is_some())
        .map(|row| row.id)
        .collect();
    let after = following_with_file(&order, track_id, &with_file);

    let source = client.to_string();
    if let Err(error) = queue_clear(&state.pool).await {
        return queue_error_response(id, error.into());
    }
    if let Err(error) = queue_add(&state.pool, &after, &source).await {
        return queue_error_response(id, error);
    }
    match state.player.play(Some(track_id), &source).await {
        Ok(()) => state_response(id, state).await,
        Err(error) => player_error_response(id, "likes.play", error),
    }
}

/// The ids after `track_id` in `order` that have a file, in order.
fn following_with_file(order: &[i64], track_id: i64, with_file: &HashSet<i64>) -> Vec<i64> {
    order
        .iter()
        .skip_while(|&&id| id != track_id)
        .skip(1)
        .filter(|id| with_file.contains(id))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_is_the_rest_of_the_list_that_can_play_from_disk() {
        let order = [5, 4, 3, 2, 1];
        let with_file: HashSet<i64> = [5, 4, 2, 1].into_iter().collect();

        assert_eq!(following_with_file(&order, 4, &with_file), vec![2, 1]);
        assert_eq!(
            following_with_file(&order, 1, &with_file),
            Vec::<i64>::new()
        );
        assert_eq!(
            following_with_file(&order, 9, &with_file),
            Vec::<i64>::new()
        );
    }
}
