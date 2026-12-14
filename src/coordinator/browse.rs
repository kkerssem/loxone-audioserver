use std::{sync::Arc, time::Duration};

use crate::{
    radio::{self, is_radio_service},
    remote::{BrowseResult, GlobalSearchResultBody},
    speaker::{RadioHit, SpeakerBackend, SpeakerKind, SpeakerManager},
};
use tracing::warn;

/// How long the airable search may hold up the TuneIn answer (a KEF search took 2–3 s).
const AIRABLE_SEARCH_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn empty_browse(id: &str, start: usize) -> BrowseResult {
    BrowseResult {
        id: id.to_string(),
        items: vec![],
        name: String::new(),
        start,
        service: None,
        total_items: 0,
    }
}

pub(crate) async fn handle_get_media_folder(id: &str, start: usize) -> BrowseResult {
    // Local SD card / on-device library (`id` "0" = root) is not implemented.
    empty_browse(id, start)
}

pub(crate) async fn handle_get_service_folder(
    service: &str,
    folder_id: &str,
    start: usize,
    max_items: usize,
) -> BrowseResult {
    if !is_radio_service(service) {
        return empty_browse(folder_id, start);
    }
    match radio::browse_service_folder(service, folder_id, start, max_items).await {
        Ok(result) => result,
        Err(e) => {
            warn!(error = %e, service = %service, folder = %folder_id, "radio browse failed");
            empty_browse(folder_id, start)
        }
    }
}

/// The speaker airable radio is searched through: a bound KEF (W2) not known to be
/// unreachable, so a KEF that is gone does not hold up every station search.
pub(crate) fn radio_search_backend(manager: &SpeakerManager) -> Option<Arc<dyn SpeakerBackend>> {
    manager.first_reachable_speaker(|kind| kind == SpeakerKind::KefStream800)
}

/// The TuneIn search, with the stations `radio_search` finds in airable as one more section.
pub(crate) async fn handle_global_search(
    provider_spec: &str,
    query: &str,
    radio_search: Option<Arc<dyn SpeakerBackend>>,
) -> GlobalSearchResultBody {
    let is_tunein = provider_spec
        .split('@')
        .next()
        .unwrap_or(provider_spec)
        .starts_with("tunein");
    if !is_tunein {
        return GlobalSearchResultBody::empty();
    }
    let limits = radio::parse_tunein_provider_spec(provider_spec);
    radio::remember_tunein_query(query);
    let (mut body, hits) = tokio::join!(
        radio::global_search_tunein(query, &limits),
        search_airable(radio_search, query, limits.station as usize),
    );
    if let (Some(inner), false) = (body.result.as_mut(), hits.is_empty()) {
        inner.airable = Some(radio::airable::search_category(&hits));
    }
    body
}

/// Up to `count` airable stations for `query`; none without a KEF, or when it fails.
async fn search_airable(
    backend: Option<Arc<dyn SpeakerBackend>>,
    query: &str,
    count: usize,
) -> Vec<RadioHit> {
    let Some(backend) = backend.filter(|_| count > 0) else {
        return vec![];
    };
    match tokio::time::timeout(AIRABLE_SEARCH_TIMEOUT, backend.search_radio(query, count)).await {
        Ok(Ok(hits)) => {
            radio::airable::remember(&hits);
            hits
        }
        Ok(Err(e)) => {
            warn!(error = %e, "airable radio search failed");
            vec![]
        }
        Err(_) => {
            warn!("airable radio search timed out");
            vec![]
        }
    }
}

pub(crate) async fn handle_search_category(
    service: &str,
    kind: &str,
    query: &str,
    start: usize,
    max_items: usize,
) -> BrowseResult {
    if service.eq_ignore_ascii_case("radio") {
        radio::search_category_tunein(kind, query, start, max_items).await
    } else {
        empty_browse(kind, start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speaker::{ServiceRows, SpeakerStatus};

    /// A speaker that only searches radio: these hits, or an error without any.
    struct Searcher(Option<Vec<RadioHit>>);

    #[async_trait::async_trait]
    impl SpeakerBackend for Searcher {
        async fn status(&self) -> anyhow::Result<SpeakerStatus> {
            anyhow::bail!("not used")
        }
        async fn play(&self) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
        async fn pause(&self) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
        async fn set_volume(&self, _: u8) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
        async fn power(&self, _: bool) -> anyhow::Result<()> {
            anyhow::bail!("not used")
        }
        async fn browse(&self, _: &str, _: usize, _: usize) -> anyhow::Result<ServiceRows> {
            anyhow::bail!("not used")
        }
        async fn search_radio(&self, _: &str, count: usize) -> anyhow::Result<Vec<RadioHit>> {
            let hits = self
                .0
                .clone()
                .ok_or_else(|| anyhow::anyhow!("speaker gone"))?;
            Ok(hits.into_iter().take(count).collect())
        }
    }

    #[tokio::test]
    async fn airable_hits_come_from_the_kef_and_are_remembered() {
        let hit = RadioHit {
            id: "555001".into(),
            name: "Radio Paradise Main Mix".into(),
            icon: None,
        };
        let kef: Arc<dyn SpeakerBackend> = Arc::new(Searcher(Some(vec![hit.clone()])));
        assert_eq!(
            search_airable(Some(kef.clone()), "paradise", 5).await,
            vec![hit]
        );
        assert!(radio::airable::known_station("airable:radio:555001").is_some());
        // No KEF, no stations asked for, or a failing speaker: no section.
        assert!(search_airable(None, "paradise", 5).await.is_empty());
        assert!(search_airable(Some(kef), "paradise", 0).await.is_empty());
        let gone: Arc<dyn SpeakerBackend> = Arc::new(Searcher(None));
        assert!(search_airable(Some(gone), "paradise", 5).await.is_empty());
    }

    #[tokio::test]
    async fn get_media_folder_is_empty_library_root() {
        let result = handle_get_media_folder("0", 0).await;
        assert_eq!(result.id, "0");
        assert_eq!(result.start, 0);
        assert!(result.items.is_empty());
    }

    #[test]
    fn empty_browse_carries_id_and_start() {
        let result = empty_browse("library/1", 25);
        assert_eq!(result.id, "library/1");
        assert_eq!(result.start, 25);
        assert_eq!(result.total_items, 0);
    }

    #[tokio::test]
    async fn non_radio_browse_and_search_are_empty() {
        let folder = handle_get_service_folder("spotify", "start", 0, 50).await;
        assert!(folder.items.is_empty());
        let search = handle_search_category("spotify", "track", "x", 0, 50).await;
        assert!(search.items.is_empty());
        let global = handle_global_search("spotify@qobuz", "x", None).await;
        let inner = global.result.expect("empty search keeps result envelope");
        assert!(inner.tracks.is_none() && inner.station.is_none());
    }
}
