//! Cursor pagination (`cursor` param in, `response_metadata.next_cursor` out).

use std::collections::HashSet;
use std::future::Future;

use futures::stream::{self, Stream, TryStreamExt};

use crate::ApiError;

/// Most pages one walk reads (a List, a comment history or thread, saved items): bounds a server
/// that keeps handing out fresh cursors.
pub(crate) const MAX_PAGES: usize = 50;

/// One page of a cursor-paginated method.
#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Cursor for the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// Walks every page of a cursor-paginated method, yielding items in order.
///
/// `fetch` gets `None` for the first page, then each page's `next_cursor`. Stops when a page has
/// no cursor, or when Slack hands back a cursor already followed (a loop guard that also catches
/// cycles such as `a -> b -> a`).
///
/// ```no_run
/// # use futures::TryStreamExt;
/// # use slackless_api::{ApiError, SlackApi, paginate};
/// # async fn example(api: &SlackApi) -> Result<(), ApiError> {
/// let all: Vec<_> = paginate(|c| api.users_list(Some(200), c)).try_collect().await?;
/// # let _ = all;
/// # Ok(())
/// # }
/// ```
pub fn paginate<T, F, Fut>(fetch: F) -> impl Stream<Item = Result<T, ApiError>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Page<T>, ApiError>>,
{
    paginate_at_most(usize::MAX, fetch)
}

/// [`paginate`] that also stops after `max_pages` pages, for walks a server could keep going with
/// ever-new cursors.
pub(crate) fn paginate_at_most<T, F, Fut>(
    max_pages: usize,
    fetch: F,
) -> impl Stream<Item = Result<T, ApiError>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Page<T>, ApiError>>,
{
    // State: Some(cursor) while there is a page to fetch (None when done), every cursor followed
    // so far, and how many more pages may be fetched.
    let initial = (max_pages > 0).then_some(None::<String>);
    stream::try_unfold(
        (fetch, initial, HashSet::new(), max_pages),
        |(mut fetch, state, mut followed, pages_left)| async move {
            let Some(cursor) = state else {
                return Ok::<_, ApiError>(None);
            };
            let page = fetch(cursor).await?;
            let pages_left = pages_left.saturating_sub(1);
            // `insert` is false for a cursor already followed: a cycle ends the walk.
            let next = page
                .next_cursor
                .filter(|c| pages_left > 0 && !c.is_empty() && followed.insert(c.clone()))
                .map(Some);
            Ok(Some((page.items, (fetch, next, followed, pages_left))))
        },
    )
    .map_ok(|items| stream::iter(items.into_iter().map(Ok)))
    .try_flatten()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::StreamExt as _;

    use super::*;

    #[tokio::test]
    async fn paginate_stops_when_slack_hands_back_a_cursor_already_followed() {
        // (cursor asked for, items, next_cursor) per page: a cursor repeated right away
        // (a -> a) or after a detour (a -> b -> a) ends the walk with every page read once.
        let self_loop: &[(Option<&str>, &[u32], &str)] =
            &[(None, &[1, 2], "a"), (Some("a"), &[3], "a")];
        let two_cycle: &[(Option<&str>, &[u32], &str)] = &[
            (None, &[1], "a"),
            (Some("a"), &[2], "b"),
            (Some("b"), &[3], "a"),
        ];
        for pages in [self_loop, two_cycle] {
            let fetches = AtomicUsize::new(0);
            let items: Vec<u32> = paginate(|cursor| {
                assert!(
                    fetches.fetch_add(1, Ordering::SeqCst) < pages.len(),
                    "a page was fetched twice: {pages:?}"
                );
                let (_, items, next) = pages
                    .iter()
                    .find(|(asked, ..)| *asked == cursor.as_deref())
                    .copied()
                    .unwrap_or_else(|| panic!("unexpected cursor {cursor:?}"));
                async move {
                    Ok(Page {
                        items: items.to_vec(),
                        next_cursor: Some(next.to_owned()),
                    })
                }
            })
            .try_collect()
            .await
            .unwrap();
            assert_eq!(items, [1, 2, 3]);
        }
    }

    #[tokio::test]
    async fn paginate_continues_past_empty_page_with_cursor() {
        let items: Vec<u32> = paginate(|cursor| async move {
            match cursor.as_deref() {
                None => Ok(Page {
                    items: vec![],
                    next_cursor: Some("p2".to_owned()),
                }),
                Some("p2") => Ok(Page {
                    items: vec![10, 20],
                    next_cursor: None,
                }),
                other => panic!("unexpected cursor: {other:?}"),
            }
        })
        .try_collect()
        .await
        .unwrap();

        assert_eq!(items, vec![10, 20]);
    }

    #[tokio::test]
    async fn paginate_propagates_mid_stream_errors() {
        let res: Result<Vec<u32>, ApiError> = paginate(|cursor| async move {
            match cursor.as_deref() {
                None => Ok(Page {
                    items: vec![1],
                    next_cursor: Some("p2".to_owned()),
                }),
                Some("p2") => Err(ApiError::Slack("internal_error".to_owned())),
                other => panic!("unexpected cursor: {other:?}"),
            }
        })
        .try_collect()
        .await;

        assert!(matches!(res, Err(ApiError::Slack(ref e)) if e == "internal_error"));
    }

    #[tokio::test]
    async fn paginate_at_most_stops_after_max_pages() {
        // A server handing out a fresh cursor on every page (read at most five, so a walk that
        // ignores the cap fails instead of running forever).
        let items: Vec<u32> = paginate_at_most(3, |cursor| async move {
            let n = cursor.map_or(0, |c| c.parse::<u32>().unwrap());
            Ok(Page {
                items: vec![n],
                next_cursor: Some((n + 1).to_string()),
            })
        })
        .take(5)
        .try_collect()
        .await
        .unwrap();
        assert_eq!(items, [0, 1, 2]);
    }

    #[tokio::test]
    async fn paginate_stops_on_an_empty_cursor() {
        // Slack ends a walk with `next_cursor: ""`.
        let fetches = AtomicUsize::new(0);
        let items: Vec<u32> = paginate(|_cursor| {
            fetches.fetch_add(1, Ordering::SeqCst);
            async {
                Ok(Page {
                    items: vec![1],
                    next_cursor: Some(String::new()),
                })
            }
        })
        .take(3)
        .try_collect()
        .await
        .unwrap();
        assert_eq!(items, [1]);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn paginate_at_most_zero_fetches_no_pages() {
        let calls = AtomicUsize::new(0);
        let items: Vec<u32> = paginate_at_most(0, |_cursor| {
            calls.fetch_add(1, Ordering::Relaxed);
            async {
                Ok(Page {
                    items: vec![1],
                    next_cursor: None,
                })
            }
        })
        .try_collect()
        .await
        .expect("empty stream");
        assert!(items.is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}
