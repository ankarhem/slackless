//! Startup hydration, unread prefetching, activity/saved loading, and team resolution.

use super::*;

impl<B: Backend> Core<B> {
    /// Startup hydrate: runs independent Slack API fetches concurrently (`tokio::join!`), then
    /// persists and emits their results in deterministic order (`client.userBoot`, `client.dms`,
    /// `users.conversations`, `users.list`, `client.counts`, `users.channelSections.list`,
    /// `emoji.list`, usergroups, app commands, and one [`Event::SidebarChanged`] at the end).
    /// Every step reports its own failure without aborting the rest. Ephemeral messages left from
    /// a past session are dropped first.
    #[cfg(test)]
    pub async fn hydrate(&self) {
        run_hydrate(
            self.ctx(),
            Arc::clone(&self.self_user_id),
            Arc::clone(&self.teams_asked),
            Arc::clone(&self.conversations_asked),
            self.tasks.clone(),
        )
        .await;
    }

    /// Launch [`Self::hydrate`] concurrently on this core's tracked task set so RTM and command
    /// handling start immediately without waiting for full workspace hydration. The returned
    /// future resolves once hydration has finished (or was aborted).
    pub(super) fn spawn_hydrate(&self) -> impl Future<Output = ()> + Send + 'static {
        let ctx = self.ctx();
        let self_user_id = Arc::clone(&self.self_user_id);
        let teams_asked = Arc::clone(&self.teams_asked);
        let conversations_asked = Arc::clone(&self.conversations_asked);
        let tasks = self.tasks.clone();
        let (done, hydrated) = tokio::sync::oneshot::channel::<()>();
        self.tasks.spawn(async move {
            run_hydrate(ctx, self_user_id, teams_asked, conversations_asked, tasks).await;
            let _ = done.send(());
        });
        async move {
            let _ = hydrated.await;
        }
    }

    /// Later / Saved items (`saved.list` across active, completed, and archived tabs), hydrated
    /// through `messages.list` so the Saved view and message markers stay synced across devices.
    pub(super) fn fetch_saved(&self) {
        spawn_fetch_saved(&self.tasks, self.backend.clone(), self.events.clone());
    }

    /// One page of the Activity feed (`activity.feed`): announces [`Event::ActivityView`] when it
    /// lands, or the same event carrying the error text when it does not. `with_bodies` also
    /// hydrates the rows through `messages.list` (the view wants bodies; the boot fetch that feeds
    /// the badges does not). Passing a non-empty `cursor` fetches the next older page and marks
    /// the event as a continuation.
    ///
    /// Every page-one request takes a ticket from [`Core::activity_page_seq`]; the newest ticket
    /// wins, so a boot answer or an older filter's page one landing late is dropped instead of
    /// replacing the rows on screen.
    pub(super) fn fetch_activity(
        &self,
        with_bodies: bool,
        cursor: Option<String>,
        filter: crate::api::ActivityFeedFilter,
    ) {
        let cursor = cursor.filter(|c| !c.is_empty());
        let ticket = if with_bodies && cursor.is_none() {
            Some((
                Arc::clone(&self.activity_page_seq),
                self.activity_page_seq.fetch_add(1, Ordering::SeqCst) + 1,
            ))
        } else {
            None
        };
        spawn_fetch_activity(
            &self.tasks,
            self.backend.clone(),
            self.events.clone(),
            with_bodies,
            cursor,
            filter,
            ticket,
        );
    }
}

async fn run_hydrate<B: Backend>(
    ctx: TaskCtx<B>,
    self_user_id: Arc<Mutex<Option<UserId>>>,
    teams_asked: Arc<Mutex<HashSet<TeamId>>>,
    conversations_asked: Arc<Mutex<HashSet<ChannelId>>>,
    tasks: TaskTracker,
) {
    let ws = ctx.workspace.clone();
    if let Err(e) = with_store(&ctx.store, move |s| s.drop_ephemeral(&ws)).await {
        ctx.events.report("store", e);
    }
    // A counts snapshot can only prove a tail when no websocket connect happened since it was
    // requested (see `TaskCtx::conn_epoch`).
    let counts_epoch = ctx.conn_epoch.load(Ordering::SeqCst);
    let (
        boot_res,
        dms_res,
        members_res,
        users_res,
        counts_res,
        sections_res,
        emoji_res,
        groups_res,
        commands_res,
    ) = tokio::join!(
        ctx.backend.user_boot(),
        ctx.backend.dm_list(),
        ctx.backend.channel_memberships(),
        ctx.backend.users(),
        ctx.backend.counts(),
        ctx.backend.channel_sections(),
        ctx.backend.custom_emoji(),
        ctx.backend.usergroups(),
        ctx.backend.app_commands(),
    );
    let mut boot_external_teams: Vec<TeamId> = Vec::new();
    match boot_res {
        Ok(boot) => {
            let team = boot.team.clone();
            let prefs = boot.prefs.clone();
            let self_subteams = boot.subteams.as_ref().map(|s| s.self_ids.clone());
            let ws = ctx.workspace.clone();
            let stored = with_store(&ctx.store, move |store| {
                // `client.userBoot` objects omit `is_member`, so a row the membership
                // sync already marked must keep its flag: the front-end rebuilds its
                // snapshot on this step's event, before `users.conversations` runs.
                let mut convs: Vec<_> = boot.channels.into_iter().chain(boot.ims).collect();
                let mut ext_teams = Vec::new();
                for c in &convs {
                    if c.is_external_connect() || c.is_org_shared {
                        for tid in c.external_team_ids(Some(&ws)) {
                            if !ext_teams.contains(&tid) {
                                ext_teams.push(tid);
                            }
                        }
                        if let Some(host) = c.host_team_id()
                            && host != ws
                            && !ext_teams.contains(&host)
                        {
                            ext_teams.push(host);
                        }
                    }
                }
                let ids: Vec<ChannelId> = convs.iter().map(|c| c.id.clone()).collect();
                let member = store.member_flags(&ws, &ids)?;
                for conversation in &mut convs {
                    conversation.is_member |= member.contains(&conversation.id);
                }
                store.merge_conversations(&ws, &convs)?;
                if let Some(me) = &boot.self_user {
                    store.upsert_user(&ws, me)?;
                }
                Ok((ids, boot.self_user.map(|me| me.id), ext_teams))
            })
            .await;
            match stored {
                Ok((ids, me, ext_teams)) => {
                    boot_external_teams = ext_teams;
                    ctx.events.emit(Event::Conversations(ids));
                    if let Some(me) = me {
                        *self_user_id.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(me.clone());
                        ctx.events.emit(Event::UsersChanged(vec![me]));
                    }
                    if let Some(self_subteams) = self_subteams {
                        ctx.events.emit(Event::SelfUsergroups(self_subteams));
                    }
                }
                Err(e) => ctx.events.report("hydrate", e),
            }
            if let Some(team) = team {
                let ws = ctx.workspace.clone();
                if let Err(e) = with_store(&ctx.store, move |s| s.upsert_team(&ws, &team)).await {
                    ctx.events.report("hydrate team", e);
                }
            }
            if let Some(prefs) = prefs {
                let ws = ctx.workspace.clone();
                if let Err(e) = with_store(&ctx.store, move |s| s.replace_prefs(&ws, &prefs)).await
                {
                    ctx.events.report("hydrate prefs", e);
                }
            }
        }
        Err(e) => ctx.events.report("client.userBoot", e.into()),
    }
    match dms_res {
        Ok(dms) => {
            let ws = ctx.workspace.clone();
            let stored = with_store(&ctx.store, move |store| {
                let mut ids = Vec::new();
                for conversation in &dms {
                    // `client.userBoot` caps its channel list, so newer group DMs only
                    // ever arrive here; merging keeps boot's richer rows intact.
                    store.merge_conversation(&ws, conversation)?;
                    ids.push(conversation.id.clone());
                }
                Ok(ids)
            })
            .await;
            match stored {
                Ok(ids) if !ids.is_empty() => {
                    ctx.events.emit(Event::Conversations(ids));
                }
                Ok(_) => {}
                Err(e) => ctx.events.report("client.dms", e),
            }
        }
        Err(e) => ctx.events.report("client.dms", e.into()),
    }
    match members_res {
        Ok(members) => {
            let ws = ctx.workspace.clone();
            let flipped = with_store(&ctx.store, move |s| {
                // Ensure any joined channel returned by `users.conversations` that `client.userBoot`
                // omitted (or when `user_boot` failed) is inserted before updating memberships.
                let mut ids = Vec::with_capacity(members.len());
                let mut inserted = Vec::new();
                for mut conv in members {
                    ids.push(conv.id.clone());
                    if s.conversation(&ws, &conv.id)?.is_none() {
                        conv.is_member = true;
                        inserted.push(conv.id.clone());
                        s.upsert_conversation(&ws, &conv)?;
                    }
                }
                let mut changed = s.set_channel_memberships(&ws, &ids)?;
                for id in inserted {
                    if !changed.contains(&id) {
                        changed.push(id);
                    }
                }
                Ok(changed)
            })
            .await;
            match flipped {
                Ok(flipped) if !flipped.is_empty() => {
                    ctx.events.emit(Event::Conversations(flipped));
                }
                Ok(_) => {}
                Err(e) => ctx.events.report("users.conversations", e),
            }
        }
        Err(e) => ctx.events.report("users.conversations", e.into()),
    }
    match users_res {
        Ok(users) => {
            let ws = ctx.workspace.clone();
            let stored = with_store(&ctx.store, move |store| {
                store.upsert_users(&ws, &users)?;
                Ok(users.into_iter().map(|user| user.id).collect())
            })
            .await;
            match stored {
                Ok(ids) => {
                    ctx.events.emit(Event::UsersChanged(ids));
                }
                Err(e) => ctx.events.report("hydrate users", e),
            }
        }
        Err(e) => ctx.events.report("users.list", e.into()),
    }
    let mut prefetched_channels: HashSet<ChannelId> = HashSet::new();
    let mut counts_dm_ids: Vec<ChannelId> = Vec::new();
    match counts_res {
        Ok(counts) => {
            counts_dm_ids.extend(
                counts
                    .mpims
                    .iter()
                    .chain(&counts.ims)
                    .map(|entry| entry.id.clone()),
            );
            let targets = select_prefetch_targets(&counts);
            prefetched_channels.extend(targets.iter().map(|(id, _)| id.clone()));
            if !targets.is_empty() {
                let events = ctx.events.clone();
                let ctx_pre = ctx.clone();
                spawn_tracked(&tasks, &events, "unread prefetch", async move {
                    prefetch_targets(ctx_pre, targets, false, counts_epoch).await
                });
            }
            ctx.events.emit(Event::Counts(Box::new(counts)));
        }
        Err(e) => ctx.events.report("client.counts", e.into()),
    }
    match sections_res {
        Ok(sections) => {
            let ws = ctx.workspace.clone();
            if let Err(e) =
                with_store(&ctx.store, move |s| s.replace_sections(&ws, &sections)).await
            {
                ctx.events.report("hydrate sections", e);
            }
        }
        Err(e) => ctx.events.report("users.channelSections.list", e.into()),
    }
    match emoji_res {
        Ok(emoji) => {
            let ws = ctx.workspace.clone();
            let emoji: Vec<(String, String)> = emoji.into_iter().collect();
            if let Err(e) =
                with_store(&ctx.store, move |s| s.replace_custom_emoji(&ws, &emoji)).await
            {
                ctx.events.report("hydrate emoji", e);
            }
        }
        Err(e) => ctx.events.report("emoji.list", e.into()),
    }
    match groups_res {
        Ok(groups) => {
            let active: Vec<_> = groups
                .into_iter()
                .filter(|g| !g.is_deleted() && !g.handle.is_empty())
                .collect();
            if !active.is_empty() {
                ctx.events.emit(Event::Usergroups(active));
            }
        }
        Err(e) if e.is_auth_expired() => ctx.events.report("usergroups.list", e.into()),
        Err(e) => tracing::warn!(%e, "hydrate usergroups.list failed"),
    }
    match commands_res {
        Ok(commands) if !commands.is_empty() => {
            ctx.events.emit(Event::AppCommands(commands));
        }
        Ok(_) => {}
        Err(e) if e.is_auth_expired() => ctx.events.report("client.appCommands", e.into()),
        Err(e) => tracing::warn!(%e, "hydrate client.appCommands failed"),
    }
    ctx.events.emit(Event::SidebarChanged);
    if !boot_external_teams.is_empty() {
        let ctx_teams = ctx.clone();
        tasks.spawn(async move {
            resolve_teams(ctx_teams, teams_asked, boot_external_teams).await;
        });
    }
    spawn_hydrate_missing_dms(&tasks, ctx.clone(), conversations_asked, counts_dm_ids);
    spawn_fetch_dm_previews(&tasks, ctx.clone(), prefetched_channels);
    // The Activity badges need the feed's unread state; last, so the boot's own events
    // keep their order. The boot fetch skips the `messages.list` hydration (the view
    // asks for it with bodies when it opens).
    spawn_fetch_activity(
        &tasks,
        ctx.backend.clone(),
        ctx.events.clone(),
        false,
        None,
        crate::api::ActivityFeedFilter::default(),
        Some((Arc::clone(&ctx.activity_page_seq), 0)),
    );
    spawn_fetch_saved(&tasks, ctx.backend.clone(), ctx.events.clone());
}

fn spawn_fetch_saved<B: Backend>(tasks: &TaskTracker, backend: B, events: Emitter) {
    spawn_tracked(tasks, &events.clone(), "saved.list", async move {
        let loaded = load_saved_items(&backend, &events).await;
        answer_load(&events, loaded, Event::SavedLoaded)
    });
}

fn spawn_fetch_activity<B: Backend>(
    tasks: &TaskTracker,
    backend: B,
    events: Emitter,
    with_bodies: bool,
    cursor: Option<String>,
    filter: crate::api::ActivityFeedFilter,
    page_one_ticket: Option<(Arc<AtomicU64>, u64)>,
) {
    let cursor = cursor.filter(|c| !c.is_empty());
    spawn_tracked(tasks, &events.clone(), "activity.feed", async move {
        let requested_cursor = cursor.clone();
        // A page-one answer is only good while its ticket is the newest: a boot answer (ticket
        // 0) or an older filter's page one must not overwrite the rows a newer request owns.
        let superseded = || {
            page_one_ticket
                .as_ref()
                .is_some_and(|(seq, ticket)| seq.load(Ordering::SeqCst) != *ticket)
        };
        match backend.activity_feed(cursor, filter).await {
            Ok(mut feed) => {
                if with_bodies {
                    hydrate_activity(&backend, &events, &mut feed).await;
                }
                if superseded() {
                    tracing::debug!("activity.feed: dropped a superseded page one");
                    return Ok(());
                }
                events.emit(Event::ActivityView {
                    feed: Ok(Box::new(feed)),
                    cursor: requested_cursor,
                });
                Ok(())
            }
            Err(e) => {
                if superseded() {
                    tracing::debug!("activity.feed: dropped a superseded page-one error");
                    return Ok(());
                }
                events.emit(Event::ActivityView {
                    feed: Err(e.to_string()),
                    cursor: requested_cursor,
                });
                Err(e.into())
            }
        }
    });
}

/// Fetches `conversations.info` for `channel` and, when the result is a group DM without
/// `members`, also fetches `conversations.members`. Returns `(conversation, members_incomplete)`
/// where `members_incomplete` is true only if an MPIM's member lookup came back empty or failed
/// non-transiently (so callers can avoid retrying it on every message/reconnect).
pub(super) async fn fetch_hydrated_conversation<B: Backend>(
    backend: &B,
    channel: &ChannelId,
    mark_open_if_dm: bool,
) -> Result<(crate::types::Conversation, bool), ApiError> {
    let mut conv = wait_out_rate_limits(|| backend.conversation_info(channel.clone())).await?;
    if mark_open_if_dm && matches!(conv.kind(), ConversationKind::Im | ConversationKind::Mpim) {
        conv.is_open = true;
    }
    let mut members_permanently_incomplete = false;
    if conv.kind() == ConversationKind::Mpim && conv.members.is_empty() {
        match wait_out_rate_limits(|| backend.conversation_members(channel.clone())).await {
            Ok(listed) if !listed.is_empty() => conv.members = listed,
            Ok(_) => members_permanently_incomplete = true,
            Err(e) if e.is_auth_expired() => return Err(e),
            Err(e) if crate::outbox::is_transient_send_error(&e) => {
                // Persist `conv` now (its `mpdm-…` fallback label renders immediately) and
                // release `conversations_asked` so a later event/open retries `members`.
                tracing::debug!(%channel, %e, "hydrated mpim members transiently failed; will retry");
            }
            Err(e) => {
                tracing::debug!(%channel, %e, "hydrated mpim members fetch failed");
                members_permanently_incomplete = true;
            }
        }
    }
    Ok((conv, members_permanently_incomplete))
}

fn spawn_hydrate_missing_dms<B: Backend>(
    tasks: &TaskTracker,
    ctx: TaskCtx<B>,
    conversations_asked: Arc<Mutex<HashSet<ChannelId>>>,
    counts_dm_ids: Vec<ChannelId>,
) {
    let events = ctx.events.clone();
    spawn_tracked(tasks, &events, "hydrate dms", async move {
        hydrate_missing_dm_metadata(ctx, conversations_asked, counts_dm_ids).await
    });
}

/// Hydrates any DM/MPIM listed in `counts_dm_ids` that is missing from the local store, and
/// populates `members` for stored non-archived MPIMs whose `members` list is empty (e.g. rows
/// delivered by `client.dms` or `conversations.info`, which omit MPIM member arrays).
///
/// Shares `conversations_asked` with live hydration so boot/reconnect scans never overlap and
/// permanently failing or empty-member MPIMs are not re-requested on every reconnect. Emits at
/// most one [`Event::Conversations`] per batch to avoid N full snapshot rebuilds on startup.
pub(super) async fn hydrate_missing_dm_metadata<B: Backend>(
    ctx: TaskCtx<B>,
    conversations_asked: Arc<Mutex<HashSet<ChannelId>>>,
    counts_dm_ids: Vec<ChannelId>,
) -> Result<(), CoreError> {
    let ws = ctx.workspace.clone();
    let (missing, memberless_mpims) = with_store(&ctx.store, move |s| {
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        for id in counts_dm_ids {
            if seen.insert(id.clone()) && s.conversation(&ws, &id)?.is_none() {
                missing.push(id);
            }
        }
        let missing_set: HashSet<ChannelId> = missing.iter().cloned().collect();
        let memberless_mpims: Vec<ChannelId> = s
            .conversations(&ws)?
            .into_iter()
            .filter(|c| {
                c.kind() == ConversationKind::Mpim
                    && !c.is_archived
                    && c.members.is_empty()
                    && !missing_set.contains(&c.id)
            })
            .map(|c| c.id)
            .collect();
        Ok((missing, memberless_mpims))
    })
    .await?;

    let mut first = true;
    let mut hydrated_missing = Vec::new();
    for id in missing {
        if !conversations_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone())
        {
            continue;
        }
        if !std::mem::take(&mut first) {
            tokio::time::sleep(PAGE_DELAY).await;
        }
        let (conv, members_incomplete) =
            match fetch_hydrated_conversation(&ctx.backend, &id, true).await {
                Ok(res) => res,
                Err(e) if e.is_auth_expired() => {
                    conversations_asked
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    return Err(e.into());
                }
                Err(e) => {
                    if crate::outbox::is_transient_send_error(&e) {
                        conversations_asked
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                    }
                    tracing::debug!(channel = %id, %e, "hydrate missing dm info skipped");
                    continue;
                }
            };
        let ws2 = ctx.workspace.clone();
        with_store(&ctx.store, move |s| s.merge_conversation(&ws2, &conv)).await?;
        if !members_incomplete {
            conversations_asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
        }
        hydrated_missing.push(id);
    }
    if !hydrated_missing.is_empty() {
        ctx.events.emit(Event::Conversations(hydrated_missing));
    }

    let mut hydrated_members = Vec::new();
    for id in memberless_mpims {
        if !conversations_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone())
        {
            continue;
        }
        if !std::mem::take(&mut first) {
            tokio::time::sleep(PAGE_DELAY).await;
        }
        let listed =
            match wait_out_rate_limits(|| ctx.backend.conversation_members(id.clone())).await {
                Ok(listed) => listed,
                Err(e) if e.is_auth_expired() => {
                    conversations_asked
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    return Err(e.into());
                }
                Err(e) => {
                    if crate::outbox::is_transient_send_error(&e) {
                        conversations_asked
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                    }
                    tracing::debug!(channel = %id, %e, "hydrate mpim members skipped");
                    continue;
                }
            };
        if listed.is_empty() {
            continue;
        }
        let patch = crate::types::Conversation {
            id: id.clone(),
            members: listed,
            ..Default::default()
        };
        let ws2 = ctx.workspace.clone();
        with_store(&ctx.store, move |s| s.merge_conversation(&ws2, &patch)).await?;
        conversations_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        hydrated_members.push(id);
    }
    if !hydrated_members.is_empty() {
        ctx.events.emit(Event::Conversations(hydrated_members));
    }
    Ok(())
}

fn spawn_fetch_dm_previews<B: Backend>(
    tasks: &TaskTracker,
    ctx: TaskCtx<B>,
    skip_channels: HashSet<ChannelId>,
) {
    let events = ctx.events.clone();
    spawn_tracked(tasks, &events, "dm previews", async move {
        let ws2 = ctx.workspace.clone();
        let conversations = with_store(&ctx.store, move |s| s.conversations(&ws2)).await?;
        let dms: Vec<ChannelId> = conversations
            .iter()
            .filter(|c| {
                matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim)
                    && c.is_open
                    && !skip_channels.contains(&c.id)
            })
            .map(|c| c.id.clone())
            .collect();
        let ws3 = ctx.workspace.clone();
        let asked = dms.clone();
        let filled =
            with_store(&ctx.store, move |s| s.channels_with_messages(&ws3, &asked)).await?;
        let mut first = true;
        for channel in dms.iter().filter(|id| !filled.contains(*id)) {
            if !std::mem::take(&mut first) {
                tokio::time::sleep(PAGE_DELAY).await;
            }
            let message =
                match wait_out_rate_limits(|| ctx.backend.latest_message(channel.clone())).await {
                    Ok(msg) => msg,
                    Err(e) if e.is_auth_expired() => return Err(e.into()),
                    Err(e) => {
                        tracing::debug!(%channel, %e, "dm preview skipped channel");
                        continue;
                    }
                };
            let Some(message) = message else {
                continue;
            };
            ctx.unfurls.resolve(std::slice::from_ref(&message));
            let (ws4, target) = (ctx.workspace.clone(), (*channel).clone());
            with_store(&ctx.store, move |s| {
                s.upsert_message(&ws4, &target, &message)
            })
            .await?;
            ctx.events.emit(Event::StoreChanged {
                channel: (*channel).clone(),
            });
        }
        Ok(())
    });
}

/// Select up to 25 unread conversations to prefetch, prioritizing DMs, then mentions, then
/// newest activity.
pub(super) fn select_prefetch_targets(
    counts: &crate::api::ClientCounts,
) -> Vec<(ChannelId, Option<Ts>)> {
    /// Cap per hydrate/reconnect pass so workspaces with hundreds of muted unread channels
    /// stay well within Slack's Tier-3 rate limits.
    const MAX_PREFETCH: usize = 25;

    let mut targets: Vec<(ChannelId, Option<Ts>, u32, bool)> = Vec::new();
    for entry in counts.ims.iter().chain(&counts.mpims) {
        if entry.is_unread() {
            targets.push((
                entry.id.clone(),
                entry.latest.clone(),
                entry.effective_mentions(),
                true,
            ));
        }
    }
    for entry in &counts.channels {
        if entry.is_unread() {
            targets.push((
                entry.id.clone(),
                entry.latest.clone(),
                entry.effective_mentions(),
                false,
            ));
        }
    }
    // Prioritize DMs and mentions first, then newest activity first.
    targets.sort_by(|a, b| {
        b.3.cmp(&a.3)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.1.cmp(&a.1))
    });
    targets.truncate(MAX_PREFETCH);
    targets
        .into_iter()
        .map(|(id, latest, _, _)| (id, latest))
        .collect()
}

/// Prefetch recent history for unread `targets` whose local SQLite archive is behind `latest`.
/// When `force_recent` is `true` (e.g. after a websocket reconnect), only skip a channel if
/// `latest` itself is already stored locally (rather than trusting `local_newest >= latest`,
/// which a single live RTM message arriving right after reconnect can satisfy while leaving an
/// offline gap underneath).
pub(super) async fn prefetch_targets<B: Backend>(
    ctx: TaskCtx<B>,
    targets: Vec<(ChannelId, Option<Ts>)>,
    force_recent: bool,
    counts_epoch: u64,
) -> Result<(), CoreError> {
    let mut fetched = 0usize;
    for (channel, latest) in targets {
        if let Some(ref latest_ts) = latest
            && !latest_ts.as_str().is_empty()
        {
            let (ws_check, ch_check) = (ctx.workspace.clone(), channel.clone());
            let target_ts = latest_ts.clone();
            let conn_epoch = Arc::clone(&ctx.conn_epoch);
            let already_present = with_store(&ctx.store, move |s| {
                let state = s.history_floor_state(&ws_check, &ch_check)?;
                if force_recent || state.as_ref().is_some_and(|st| !st.tail_verified) {
                    let has_msg = s.message(&ws_check, &ch_check, &target_ts)?.is_some();
                    let tail_covers = state.as_ref().is_some_and(|st| st.tail >= target_ts);
                    let counts_current = conn_epoch.load(Ordering::SeqCst) == counts_epoch;
                    if has_msg && tail_covers && counts_current {
                        s.mark_history_tail_verified(&ws_check, &ch_check)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                } else {
                    Ok(state.is_some_and(|st| st.tail >= target_ts))
                }
            })
            .await?;
            if already_present {
                continue;
            }
        }
        if fetched >= 3 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        let fetched_at = now_epoch_secs();
        let epoch = ctx.conn_epoch.load(Ordering::SeqCst);
        let items = match wait_out_rate_limits(|| {
            ctx.backend
                .recent_history(channel.clone(), crate::backend::UNREADS_HISTORY_LIMIT)
        })
        .await
        {
            Ok(items) => items,
            Err(e) if e.is_auth_expired() => return Err(e.into()),
            Err(e) => {
                tracing::debug!(%channel, %e, "unread prefetch skipped channel");
                continue;
            }
        };
        fetched += 1;
        if items.is_empty() {
            continue;
        }
        ctx.unfurls.resolve(items.iter());
        let (ws_put, target) = (ctx.workspace.clone(), channel.clone());
        let conn_epoch = Arc::clone(&ctx.conn_epoch);
        with_store(&ctx.store, move |s| {
            let may_verify_tail = conn_epoch.load(Ordering::SeqCst) == epoch;
            s.upsert_history_page_with_verification(
                &ws_put,
                &target,
                &items,
                fetched_at,
                may_verify_tail,
            )
        })
        .await?;
        ctx.events.emit(Event::StoreChanged { channel });
    }
    Ok(())
}

/// Shared O(N) `messages.list` batch hydrator used by both Activity feed and Later/Saved items.
pub(super) async fn hydrate_messages_batch<B: Backend>(
    backend: &B,
    events: &Emitter,
    missing: impl IntoIterator<Item = (ChannelId, Ts)>,
) -> HashMap<(ChannelId, Ts), Message> {
    let mut grouped: HashMap<ChannelId, Vec<Ts>> = HashMap::new();
    for (channel, ts) in missing {
        let stamps = grouped.entry(channel).or_default();
        if !stamps.contains(&ts) {
            stamps.push(ts);
        }
    }
    if grouped.is_empty() {
        return HashMap::new();
    }
    let by_channel: Vec<(ChannelId, Vec<Ts>)> = grouped.into_iter().collect();
    match backend.messages_list(by_channel).await {
        Ok(bodies) => {
            let mut lookup = HashMap::new();
            for (channel, messages) in bodies {
                for msg in messages {
                    lookup.insert((channel.clone(), msg.ts.clone()), msg);
                }
            }
            lookup
        }
        Err(e) => {
            events.report("messages.list", e.into());
            HashMap::new()
        }
    }
}

/// Fills each Activity row's body through `messages.list`, one batched call per
/// [`api`] channel cap. Bundled rows that kept an inline fallback `latest_message` with
/// `message.ts != item.ts` are still requested and overwritten only when `messages.list` returns
/// a hit. For `thread_v2` rows, also requests each thread's root message in the same batch so
/// `reply_users` is populated for Slack's `" +N"` other-participants count.
pub(super) async fn hydrate_activity<B: Backend>(
    backend: &B,
    events: &Emitter,
    feed: &mut crate::api::ActivityFeed,
) {
    let needs_body =
        |item: &crate::api::ActivityItem| item.message.as_ref().is_none_or(|msg| msg.ts != item.ts);
    let mut missing = Vec::new();
    for item in &feed.items {
        if needs_body(item) {
            missing.push((item.channel.clone(), item.ts.clone()));
        }
        if item.kind == crate::api::ActivityKind::Thread
            && item.reply_users.is_empty()
            && let Some(root_ts) = item.thread_ts.as_ref().filter(|ts| !ts.as_str().is_empty())
        {
            missing.push((item.channel.clone(), root_ts.clone()));
        }
    }
    let lookup = hydrate_messages_batch(backend, events, missing).await;
    if lookup.is_empty() {
        return;
    }
    for item in &mut feed.items {
        if needs_body(item)
            && let Some(hydrated) = lookup.get(&(item.channel.clone(), item.ts.clone()))
        {
            // A bundled row (DM, app DM, channel) took its author and thread from the bundle's
            // latest message, which may be another one: the fetched message decides both. A
            // mention or thread row keeps what the feed said unless the message names a user.
            // A thread parent comes back with `thread_ts == ts`; it is not a reply.
            use crate::api::ActivityKind as Kind;
            if matches!(item.kind, Kind::Dm | Kind::App | Kind::Channel) {
                item.actor = hydrated.user.clone();
                item.thread_ts = (hydrated.thread_ts.clone()).filter(|root| *root != hydrated.ts);
            } else if item.kind != Kind::Reaction && hydrated.user.is_some() {
                item.actor = hydrated.user.clone();
            }
            item.message = Some(hydrated.clone());
        }
        if item.kind == crate::api::ActivityKind::Thread
            && item.reply_users.is_empty()
            && let Some(root_ts) = item.thread_ts.as_ref().filter(|ts| !ts.as_str().is_empty())
        {
            if let Some(root) = lookup.get(&(item.channel.clone(), root_ts.clone()))
                && !root.reply_users.is_empty()
            {
                item.reply_users = root.reply_users.clone();
            } else if let Some(msg) = item.message.as_ref() {
                if !msg.reply_users.is_empty() {
                    item.reply_users = msg.reply_users.clone();
                } else if let Some(root) = msg.root.as_deref()
                    && !root.reply_users.is_empty()
                {
                    item.reply_users = root.reply_users.clone();
                }
            }
        }
    }
}

/// Fetch saved items across Slack's Later tabs (`saved`, `completed`, `archived`), deduplicate
/// by `(channel, ts)`, and hydrate their message bodies through `messages.list`.
pub(super) async fn load_saved_items<B: Backend>(
    backend: &B,
    events: &Emitter,
) -> Result<Vec<crate::api::SavedItem>, ApiError> {
    let mut items = backend.saved_list("saved").await?;
    let mut seen: HashSet<(ChannelId, Ts)> = items
        .iter()
        .map(|item| (item.channel.clone(), item.ts.clone()))
        .collect();
    for filter in ["completed", "archived"] {
        match backend.saved_list(filter).await {
            Ok(extra) => {
                for item in extra {
                    if seen.insert((item.channel.clone(), item.ts.clone())) {
                        items.push(item);
                    }
                }
            }
            Err(e) if e.is_auth_expired() => return Err(e),
            Err(e) => tracing::debug!(filter, %e, "saved.list secondary filter failed"),
        }
    }
    let missing = items
        .iter()
        .filter(|item| item.message.is_none())
        .map(|item| (item.channel.clone(), item.ts.clone()))
        .collect::<Vec<_>>();
    let lookup = hydrate_messages_batch(backend, events, missing).await;
    if !lookup.is_empty() {
        for item in &mut items {
            if item.message.is_none() {
                item.message = lookup
                    .get(&(item.channel.clone(), item.ts.clone()))
                    .cloned();
            }
        }
    }
    Ok(items)
}

/// Answers a lazy tab load with its data, or with the error text the tab shows instead of
/// loading forever; the failure is also returned for the usual report.
pub(super) fn answer_load<T>(
    events: &Emitter,
    result: Result<T, ApiError>,
    answer: impl FnOnce(Result<T, String>) -> Event,
) -> Result<(), CoreError> {
    match result {
        Ok(data) => {
            events.emit(answer(Ok(data)));
            Ok(())
        }
        Err(e) => {
            events.emit(answer(Err(e.to_string())));
            Err(e.into())
        }
    }
}

/// `team.info` for the connected organizations of shared channels (`team_ids`), each id
/// asked once per session through `asked` (found or not).
pub(super) async fn resolve_teams<B: Backend>(
    ctx: TaskCtx<B>,
    asked: Arc<Mutex<HashSet<TeamId>>>,
    team_ids: Vec<TeamId>,
) {
    let fresh: Vec<TeamId> = {
        let mut asked = asked.lock().unwrap_or_else(PoisonError::into_inner);
        team_ids
            .into_iter()
            .filter(|id| asked.insert(id.clone()))
            .collect()
    };
    if fresh.is_empty() {
        return;
    }
    let mut teams = Vec::new();
    let mut remaining = fresh.into_iter();
    while let Some(id) = remaining.next() {
        match ctx.backend.team_info(id.clone()).await {
            Ok(team) => teams.push(team),
            Err(e) if e.is_auth_expired() => {
                let mut guard = asked.lock().unwrap_or_else(PoisonError::into_inner);
                guard.remove(&id);
                for rest in remaining {
                    guard.remove(&rest);
                }
                ctx.events.report("team.info", e.into());
                break;
            }
            Err(e) => {
                if crate::outbox::is_transient_send_error(&e) {
                    asked
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                }
                ctx.events.report("team.info", e.into());
            }
        }
    }
    if teams.is_empty() {
        return;
    }
    let ws = ctx.workspace.clone();
    let outcome = with_store(&ctx.store, move |s| {
        teams.iter().try_for_each(|team| s.upsert_team(&ws, team))
    })
    .await;
    match outcome {
        Ok(()) => {
            ctx.events.emit(Event::SidebarChanged);
        }
        Err(e) => ctx.events.report("team.info store", e),
    }
}
