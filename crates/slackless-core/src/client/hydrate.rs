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
    let mut pre_hydrate_read_states: HashMap<ChannelId, ReadState> =
        match with_store(&ctx.store, move |s| {
            let drop_res = s.drop_ephemeral(&ws);
            let states = s
                .conversations(&ws)
                .unwrap_or_default()
                .into_iter()
                .map(|conv| (conv.id.clone(), read_state(&conv)))
                .collect::<HashMap<_, _>>();
            Ok((drop_res, states))
        })
        .await
        {
            Ok((drop_res, states)) => {
                if let Err(e) = drop_res {
                    ctx.events.report("store", e.into());
                }
                states
            }
            Err(e) => {
                ctx.events.report("store", e);
                HashMap::new()
            }
        };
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
            let pre_states = pre_hydrate_read_states.clone();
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
                let existing: HashMap<ChannelId, crate::types::Conversation> = store
                    .conversations(&ws)?
                    .into_iter()
                    .map(|c| (c.id.clone(), c))
                    .collect();
                let mut changed_in_flight_ids = HashSet::new();
                for conversation in &mut convs {
                    conversation.is_member |= member.contains(&conversation.id);
                    if let Some(stored_conv) = existing.get(&conversation.id) {
                        let pre = pre_states
                            .get(&conversation.id)
                            .cloned()
                            .unwrap_or((None, None, None));
                        let changed_in_flight = read_state(stored_conv) != pre;
                        if changed_in_flight {
                            changed_in_flight_ids.insert(conversation.id.clone());
                        }
                        preserve_newer_read_state(stored_conv, conversation, changed_in_flight);
                    }
                }
                store.merge_conversations(&ws, &convs)?;
                let mut post_states = pre_states;
                for id in &ids {
                    // Keep the original pre-hydrate baseline for conversations that changed in
                    // flight so the subsequent `client.dms` merge still sees `changed_in_flight`
                    // and does not clobber an in-flight Mark Unread.
                    if changed_in_flight_ids.contains(id) {
                        continue;
                    }
                    if let Some(updated) = store.conversation(&ws, id)? {
                        post_states.insert(id.clone(), read_state(&updated));
                    }
                }
                if let Some(me) = &boot.self_user {
                    store.upsert_user(&ws, me)?;
                }
                Ok((ids, boot.self_user.map(|me| me.id), ext_teams, post_states))
            })
            .await;
            match stored {
                Ok((ids, me, ext_teams, post_states)) => {
                    pre_hydrate_read_states = post_states;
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
        Ok(mut dms) => {
            let ws = ctx.workspace.clone();
            let pre_states = pre_hydrate_read_states;
            let stored = with_store(&ctx.store, move |store| {
                let mut ids = Vec::with_capacity(dms.len());
                for conversation in &mut dms {
                    if let Some(stored_conv) = store.conversation(&ws, &conversation.id)? {
                        let pre = pre_states
                            .get(&conversation.id)
                            .cloned()
                            .unwrap_or((None, None, None));
                        let changed_in_flight = read_state(&stored_conv) != pre;
                        preserve_newer_read_state(&stored_conv, conversation, changed_in_flight);
                    }
                    // `client.userBoot` caps its channel list, so newer group DMs only
                    // ever arrive here; merging keeps boot's richer rows intact.
                    ids.push(conversation.id.clone());
                }
                store.merge_conversations(&ws, &dms)?;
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
            prefetched_channels.extend(targets.iter().map(|t| t.channel.clone()));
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
        let requested_filter = filter.clone();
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
                    filter: requested_filter,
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
                    filter: requested_filter,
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
        let pre_read_state = snapshot_read_state(&ctx, &id).await;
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
        merge_conversation_preserving_read_state(&ctx, conv, pre_read_state).await?;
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
        merge_conversation_preserving_read_state(&ctx, patch, None).await?;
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

/// One unread conversation selected for recent-history prefetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrefetchTarget {
    pub channel: ChannelId,
    pub latest: Option<Ts>,
    pub last_read: Option<Ts>,
}

impl From<(ChannelId, Option<Ts>)> for PrefetchTarget {
    fn from((channel, latest): (ChannelId, Option<Ts>)) -> Self {
        Self {
            channel,
            latest,
            last_read: None,
        }
    }
}

impl From<(ChannelId, Option<Ts>, Option<Ts>)> for PrefetchTarget {
    fn from((channel, latest, last_read): (ChannelId, Option<Ts>, Option<Ts>)) -> Self {
        Self {
            channel,
            latest,
            last_read,
        }
    }
}

/// Select up to 25 unread conversations to prefetch, prioritizing DMs, then mentions, then
/// newest activity.
pub(super) fn select_prefetch_targets(counts: &crate::api::ClientCounts) -> Vec<PrefetchTarget> {
    /// Cap per hydrate/reconnect pass so workspaces with hundreds of muted unread channels
    /// stay well within Slack's Tier-3 rate limits.
    const MAX_PREFETCH: usize = 25;

    let mut targets: Vec<(PrefetchTarget, u32, bool)> = Vec::new();
    for entry in counts.ims.iter().chain(&counts.mpims) {
        if entry.is_unread() {
            targets.push((
                PrefetchTarget {
                    channel: entry.id.clone(),
                    latest: entry.latest.clone(),
                    last_read: entry.last_read.clone(),
                },
                entry.effective_mentions(),
                true,
            ));
        }
    }
    for entry in &counts.channels {
        if entry.is_unread() {
            targets.push((
                PrefetchTarget {
                    channel: entry.id.clone(),
                    latest: entry.latest.clone(),
                    last_read: entry.last_read.clone(),
                },
                entry.effective_mentions(),
                false,
            ));
        }
    }
    // Prioritize DMs and mentions first, then newest activity first.
    targets.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.0.latest.cmp(&a.0.latest))
    });
    targets.truncate(MAX_PREFETCH);
    targets.into_iter().map(|(target, _, _)| target).collect()
}

/// Prefetch recent history for unread `targets` whose local SQLite archive does not cover the
/// unread span `[last_read, latest]`. When `force_recent` is `true` (e.g. after a websocket
/// reconnect), only skip a channel if `latest` itself is already stored locally and the stored
/// contiguous span covers both `last_read` and `latest` (rather than trusting `local_newest >=
/// latest`, which a single live RTM message or DM preview can satisfy while leaving unread history
/// underneath).
pub(super) async fn prefetch_targets<B: Backend, T: Into<PrefetchTarget>>(
    ctx: TaskCtx<B>,
    targets: Vec<T>,
    force_recent: bool,
    counts_epoch: u64,
) -> Result<(), CoreError> {
    let mut fetched = 0usize;
    for target in targets {
        let PrefetchTarget {
            channel,
            latest,
            last_read,
        } = target.into();
        if let Some(ref latest_ts) = latest
            && !latest_ts.as_str().is_empty()
        {
            let (ws_check, ch_check) = (ctx.workspace.clone(), channel.clone());
            let target_ts = latest_ts.clone();
            let last_read_ts = last_read.filter(|ts| !ts.as_str().is_empty());
            let conn_epoch = Arc::clone(&ctx.conn_epoch);
            let already_present = with_store(&ctx.store, move |s| {
                let state = s.history_floor_state(&ws_check, &ch_check)?;
                let covers_unreads = |st: &crate::store::HistoryFloorState| {
                    st.tail >= target_ts && last_read_ts.as_ref().is_none_or(|lr| st.floor <= *lr)
                };
                let can_promote_unverified = |st: &crate::store::HistoryFloorState| {
                    st.tail_verified
                        || st.floor < st.tail
                        || last_read_ts.as_ref().is_some_and(|lr| st.floor <= *lr)
                };
                if force_recent || state.as_ref().is_some_and(|st| !st.tail_verified) {
                    let has_msg = s.message(&ws_check, &ch_check, &target_ts)?.is_some();
                    let span_covers = state
                        .as_ref()
                        .is_some_and(|st| covers_unreads(st) && can_promote_unverified(st));
                    let counts_current = conn_epoch.load(Ordering::SeqCst) == counts_epoch;
                    if has_msg && span_covers && counts_current {
                        s.mark_history_tail_verified(&ws_check, &ch_check)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                } else {
                    Ok(state.as_ref().is_some_and(covers_unreads))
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
    let needs_body = |item: &crate::api::ActivityItem| {
        !item.channel.as_str().is_empty()
            && !item.ts.as_str().is_empty()
            && item.message.as_ref().is_none_or(|msg| msg.ts != item.ts)
    };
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

/// Cap on per-load `files.info` lookups when hydrating saved file items (`F...` with empty `ts`).
const MAX_SAVED_FILE_HYDRATIONS: usize = 24;
/// Bounded concurrency for saved-file `files.info` lookups.
const SAVED_FILE_HYDRATION_CONCURRENCY: usize = 4;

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
        .filter(|item| item.message.is_none() && !item.ts.as_str().is_empty())
        .map(|item| (item.channel.clone(), item.ts.clone()))
        .collect::<Vec<_>>();
    let lookup = hydrate_messages_batch(backend, events, missing).await;
    if !lookup.is_empty() {
        for item in &mut items {
            if item.message.is_none() && !item.ts.as_str().is_empty() {
                item.message = lookup
                    .get(&(item.channel.clone(), item.ts.clone()))
                    .cloned();
            }
        }
    }
    let mut file_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            (item.file.is_none()
                && item.ts.as_str().is_empty()
                && item.channel.as_str().starts_with('F'))
            .then_some(idx)
        })
        .collect();
    // Prioritize active (`InProgress`) saved files ahead of completed/archived entries.
    file_indices
        .sort_by_key(|&idx| u8::from(items[idx].state != crate::api::SavedItemState::InProgress));
    file_indices.truncate(MAX_SAVED_FILE_HYDRATIONS);
    if !file_indices.is_empty() {
        let requests: Vec<(usize, String)> = file_indices
            .into_iter()
            .map(|idx| (idx, items[idx].channel.as_str().to_owned()))
            .collect();
        let mut stream =
            futures::stream::iter(requests.into_iter().map(|(idx, file_id)| async move {
                let res = backend.files_info(file_id.clone()).await;
                (idx, file_id, res)
            }))
            .buffer_unordered(SAVED_FILE_HYDRATION_CONCURRENCY);
        while let Some((idx, file_id, res)) = stream.next().await {
            match res {
                Ok(file) => items[idx].file = Some(file),
                Err(e) if e.is_auth_expired() => return Err(e),
                Err(e) => tracing::debug!(
                    file_id = file_id.as_str(),
                    %e,
                    "files.info failed while hydrating saved file item"
                ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ClientCounts, ConversationCounts};
    use crate::client::tests::{FakeBackend, fake_core_parts};

    #[tokio::test]
    async fn prefetch_targets_does_not_skip_unread_channel_with_only_latest_message_stored() {
        let base = 1_700_000_000_i64;
        let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            user: Some(UserId::from("U1")),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        let ws = TeamId::from("T1");
        let ch_live = ChannelId::from("C_LIVE_ONLY");
        let ch_partial = ChannelId::from("C_PARTIAL_PAGE");

        let counts = ClientCounts {
            channels: vec![
                ConversationCounts {
                    id: ch_live.clone(),
                    last_read: Some(t(40)),
                    latest: Some(t(50)),
                    has_unreads: true,
                    ..Default::default()
                },
                ConversationCounts {
                    id: ch_partial.clone(),
                    last_read: Some(t(40)),
                    latest: Some(t(50)),
                    has_unreads: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let targets = select_prefetch_targets(&counts);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].last_read, Some(t(40)));
        assert_eq!(targets[1].last_read, Some(t(40)));

        let fake = FakeBackend::default();
        // Backend recent_history serves full [35..=50].
        for i in (35..=50_i64).rev() {
            fake.push_message(mk(&ch_live, i));
        }

        let (store, events, mut rx) = fake_core_parts();
        {
            let mut s = store.lock().unwrap();
            // Case 1: Only a single live/DM-preview message T50 is stored.
            s.upsert_message(&ws, &ch_live, &mk(&ch_live, 50)).unwrap();
            // Case 2: Even a verified 1-message page [T50] does not cover last_read=T40.
            s.upsert_history_page(&ws, &ch_partial, &[mk(&ch_partial, 50)], base + 600)
                .unwrap();
        }

        let media_tx = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0;
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        prefetch_targets(
            core.ctx(),
            targets.clone(),
            false,
            core.conn_epoch.load(Ordering::SeqCst),
        )
        .await
        .unwrap();

        let mut changed = HashSet::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::StoreChanged { channel } = ev {
                changed.insert(channel);
            }
        }
        assert!(
            changed.contains(&ch_live),
            "unread channel with only live T50 must not be skipped by prefetch_targets"
        );
        assert!(
            changed.contains(&ch_partial),
            "unread channel with floor T50 > last_read T40 must not be skipped by prefetch_targets"
        );
        {
            let s = store.lock().unwrap();
            assert!(
                s.message(&ws, &ch_live, &t(45)).unwrap().is_some(),
                "unread message T45 must be recovered for ch_live"
            );
            assert!(
                s.message(&ws, &ch_partial, &t(45)).unwrap().is_some(),
                "unread message T45 must be recovered for ch_partial"
            );
            let st = s.history_floor_state(&ws, &ch_live).unwrap().unwrap();
            assert_eq!(st.floor, t(35));
            assert_eq!(st.tail, t(50));
            assert!(st.tail_verified);
        }

        // Now that [T35..=T50] covers [last_read=T40, latest=T50] with tail_verified = true,
        // a second prefetch pass skips both channels without emitting StoreChanged.
        prefetch_targets(
            core.ctx(),
            targets,
            false,
            core.conn_epoch.load(Ordering::SeqCst),
        )
        .await
        .unwrap();
        let mut second_changed = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::StoreChanged { channel } = ev {
                second_changed.push(channel);
            }
        }
        assert!(
            second_changed.is_empty(),
            "channels whose verified floor <= last_read and tail >= latest should be skipped; got {second_changed:?}"
        );

        core.shutdown().await;
    }

    #[tokio::test]
    async fn prefetch_targets_does_not_skip_never_read_channel_with_single_unverified_message() {
        let base = 1_700_000_000_i64;
        let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            user: Some(UserId::from("U1")),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_NEVER_READ");

        let counts = ClientCounts {
            channels: vec![ConversationCounts {
                id: ch.clone(),
                last_read: None,
                latest: Some(t(20)),
                has_unreads: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let targets = select_prefetch_targets(&counts);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].last_read, None);

        let fake = FakeBackend::default();
        for i in (10..=20_i64).rev() {
            fake.push_message(mk(&ch, i));
        }

        let (store, events, mut rx) = fake_core_parts();
        {
            let mut s = store.lock().unwrap();
            // Only a single live/preview message T20 is stored (unverified floor == tail == T20).
            s.upsert_message(&ws, &ch, &mk(&ch, 20)).unwrap();
            let before = s.history_floor_state(&ws, &ch).unwrap().unwrap();
            assert_eq!(before.floor, t(20));
            assert_eq!(before.tail, t(20));
            assert!(!before.tail_verified);
        }

        let media_tx = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0;
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        prefetch_targets(
            core.ctx(),
            targets,
            false,
            core.conn_epoch.load(Ordering::SeqCst),
        )
        .await
        .unwrap();

        let mut changed = HashSet::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::StoreChanged { channel } = ev {
                changed.insert(channel);
            }
        }
        assert!(
            changed.contains(&ch),
            "never-read channel with only single unverified message must not be skipped"
        );
        {
            let s = store.lock().unwrap();
            assert!(
                s.message(&ws, &ch, &t(15)).unwrap().is_some(),
                "earlier message T15 must be fetched for never-read channel"
            );
            let after = s.history_floor_state(&ws, &ch).unwrap().unwrap();
            assert_eq!(after.floor, t(10));
            assert_eq!(after.tail, t(20));
            assert!(after.tail_verified);
        }

        core.shutdown().await;
    }

    #[tokio::test]
    async fn load_saved_items_skips_file_items_when_calling_messages_list() {
        use crate::api::{
            self, ActivityEntry, ActivityFeed, ActivityFeedFilter, ChannelBookmark, FilesFilter,
            MessageContent, Page, PinnedItem, PostedMessage, SavedItem, SavedItemState,
            ScheduledMessage, ScheduledMessageCreated, SectionCreated, ThreadsView, UploadFile,
            UserBoot,
        };
        use crate::backend::{
            ChannelsBackend, CollabBackend, FilesBackend, HuddleBackend, MessagingBackend,
            UsersBackend, WorkspaceBackend,
        };
        use crate::types::{
            ChannelSection, Conversation, DndStatus, File, FileId, Team, User, UserPresence,
        };

        type MessagesListCall = Vec<(ChannelId, Vec<Ts>)>;

        #[derive(Clone, Default)]
        struct SavedFileBackend {
            inner: FakeBackend,
            saved: Arc<Mutex<Vec<SavedItem>>>,
            bodies: Arc<Mutex<HashMap<ChannelId, Vec<Message>>>>,
            messages_list_calls: Arc<Mutex<Vec<MessagesListCall>>>,
            files_info_calls: Arc<Mutex<Vec<String>>>,
            auth_expired_file: Arc<Mutex<Option<String>>>,
        }

        impl WorkspaceBackend for SavedFileBackend {
            async fn user_boot(&self) -> api::Result<UserBoot> {
                self.inner.user_boot().await
            }
            async fn counts(&self) -> api::Result<ClientCounts> {
                self.inner.counts().await
            }
            async fn users(&self) -> api::Result<Vec<User>> {
                self.inner.users().await
            }
            async fn channel_sections(&self) -> api::Result<Vec<ChannelSection>> {
                self.inner.channel_sections().await
            }
            async fn custom_emoji(&self) -> api::Result<HashMap<String, String>> {
                self.inner.custom_emoji().await
            }
            async fn dm_list(&self) -> api::Result<Vec<Conversation>> {
                self.inner.dm_list().await
            }
            async fn channel_memberships(&self) -> api::Result<Vec<Conversation>> {
                self.inner.channel_memberships().await
            }
            async fn team_info(&self, team: TeamId) -> api::Result<Team> {
                self.inner.team_info(team).await
            }
        }

        impl MessagingBackend for SavedFileBackend {
            async fn history_page(
                &self,
                channel: ChannelId,
                latest: Option<Ts>,
                cursor: Option<String>,
            ) -> api::Result<Page<Message>> {
                self.inner.history_page(channel, latest, cursor).await
            }
            async fn replies_page(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                cursor: Option<String>,
            ) -> api::Result<Page<Message>> {
                self.inner.replies_page(channel, thread_ts, cursor).await
            }
            async fn messages_list(
                &self,
                ids: Vec<(ChannelId, Vec<Ts>)>,
            ) -> api::Result<HashMap<ChannelId, Vec<Message>>> {
                self.messages_list_calls.lock().unwrap().push(ids.clone());
                let bodies = self.bodies.lock().unwrap();
                Ok(ids
                    .into_iter()
                    .map(|(ch, stamps)| {
                        let msgs = bodies
                            .get(&ch)
                            .map(|all| {
                                all.iter()
                                    .filter(|m| stamps.contains(&m.ts))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        (ch, msgs)
                    })
                    .collect())
            }
            async fn latest_message(&self, channel: ChannelId) -> api::Result<Option<Message>> {
                self.inner.latest_message(channel).await
            }
            async fn recent_history(
                &self,
                channel: ChannelId,
                limit: u32,
            ) -> api::Result<Vec<Message>> {
                self.inner.recent_history(channel, limit).await
            }
            async fn post_message(
                &self,
                channel: ChannelId,
                content: MessageContent,
                thread_ts: Option<Ts>,
                broadcast: bool,
                client_msg_id: Option<String>,
            ) -> api::Result<PostedMessage> {
                self.inner
                    .post_message(channel, content, thread_ts, broadcast, client_msg_id)
                    .await
            }
            async fn add_reaction(
                &self,
                channel: ChannelId,
                ts: Ts,
                name: String,
            ) -> api::Result<()> {
                self.inner.add_reaction(channel, ts, name).await
            }
            async fn remove_reaction(
                &self,
                channel: ChannelId,
                ts: Ts,
                name: String,
            ) -> api::Result<()> {
                self.inner.remove_reaction(channel, ts, name).await
            }
            async fn threads_view(&self) -> api::Result<ThreadsView> {
                self.inner.threads_view().await
            }
            async fn activity_feed(
                &self,
                cursor: Option<String>,
                filter: ActivityFeedFilter,
            ) -> api::Result<ActivityFeed> {
                self.inner.activity_feed(cursor, filter).await
            }
            async fn activity_mark_read(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_mark_read(entries).await
            }
            async fn activity_mark_unread(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_mark_unread(entries).await
            }
            async fn activity_archive(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_archive(entries).await
            }
            async fn mark_read(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
                self.inner.mark_read(channel, ts).await
            }
            async fn mark_thread_read(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                ts: Ts,
            ) -> api::Result<()> {
                self.inner.mark_thread_read(channel, thread_ts, ts).await
            }
            async fn mark_all_read(&self) -> api::Result<()> {
                self.inner.mark_all_read().await
            }
            async fn set_thread_subscribed(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                last_read: Ts,
                subscribed: bool,
            ) -> api::Result<()> {
                self.inner
                    .set_thread_subscribed(channel, thread_ts, last_read, subscribed)
                    .await
            }
            async fn pins(&self, channel: ChannelId) -> api::Result<Vec<PinnedItem>> {
                self.inner.pins(channel).await
            }
            async fn set_pinned(
                &self,
                channel: ChannelId,
                ts: Ts,
                pinned: bool,
            ) -> api::Result<()> {
                self.inner.set_pinned(channel, ts, pinned).await
            }
            async fn bookmarks(&self, channel: ChannelId) -> api::Result<Vec<ChannelBookmark>> {
                self.inner.bookmarks(channel).await
            }
            async fn add_bookmark(
                &self,
                channel: ChannelId,
                title: String,
                url: String,
            ) -> api::Result<()> {
                self.inner.add_bookmark(channel, title, url).await
            }
            async fn schedule_message(
                &self,
                channel: ChannelId,
                post_at: u64,
                content: MessageContent,
                thread_ts: Option<Ts>,
            ) -> api::Result<ScheduledMessageCreated> {
                self.inner
                    .schedule_message(channel, post_at, content, thread_ts)
                    .await
            }
            async fn scheduled_messages(&self) -> api::Result<Vec<ScheduledMessage>> {
                self.inner.scheduled_messages().await
            }
            async fn delete_scheduled_message(
                &self,
                channel: ChannelId,
                scheduled_message_id: String,
            ) -> api::Result<()> {
                self.inner
                    .delete_scheduled_message(channel, scheduled_message_id)
                    .await
            }
            async fn saved_list(&self, filter: &'static str) -> api::Result<Vec<SavedItem>> {
                if filter == "saved" {
                    Ok(self.saved.lock().unwrap().clone())
                } else {
                    Ok(Vec::new())
                }
            }
        }

        impl ChannelsBackend for SavedFileBackend {
            async fn conversation_info(&self, channel: ChannelId) -> api::Result<Conversation> {
                self.inner.conversation_info(channel).await
            }
            async fn conversation_members(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
                self.inner.conversation_members(channel).await
            }
            async fn leave_conversation(&self, channel: ChannelId) -> api::Result<()> {
                self.inner.leave_conversation(channel).await
            }
            async fn move_channel(
                &self,
                insert: Option<(String, ChannelId)>,
                remove: Option<(String, ChannelId)>,
            ) -> api::Result<()> {
                self.inner.move_channel(insert, remove).await
            }
            async fn join_conversation(&self, channel: ChannelId) -> api::Result<Conversation> {
                self.inner.join_conversation(channel).await
            }
            async fn set_topic(
                &self,
                channel: ChannelId,
                topic: String,
            ) -> api::Result<Conversation> {
                self.inner.set_topic(channel, topic).await
            }
            async fn set_purpose(
                &self,
                channel: ChannelId,
                purpose: String,
            ) -> api::Result<Conversation> {
                self.inner.set_purpose(channel, purpose).await
            }
            async fn channel_managers(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
                self.inner.channel_managers(channel).await
            }
            async fn open_dm(&self, users: Vec<UserId>) -> api::Result<Conversation> {
                self.inner.open_dm(users).await
            }
            async fn create_section(&self, name: String) -> api::Result<SectionCreated> {
                self.inner.create_section(name).await
            }
            async fn rename_section(
                &self,
                section: String,
                name: String,
                emoji: String,
            ) -> api::Result<()> {
                self.inner.rename_section(section, name, emoji).await
            }
            async fn delete_section(&self, section: String) -> api::Result<()> {
                self.inner.delete_section(section).await
            }
            async fn set_starred(&self, channel: ChannelId, starred: bool) -> api::Result<()> {
                self.inner.set_starred(channel, starred).await
            }
            async fn create_channel(
                &self,
                name: String,
                is_private: bool,
            ) -> api::Result<Conversation> {
                self.inner.create_channel(name, is_private).await
            }
        }

        impl UsersBackend for SavedFileBackend {
            async fn user_info(&self, user: UserId) -> api::Result<User> {
                self.inner.user_info(user).await
            }
            async fn user_presence(&self, user: UserId) -> api::Result<UserPresence> {
                self.inner.user_presence(user).await
            }
            async fn set_notification_pref(
                &self,
                channel: ChannelId,
                name: &'static str,
                value: &'static str,
            ) -> api::Result<()> {
                self.inner.set_notification_pref(channel, name, value).await
            }
            async fn dnd_info(&self, user: UserId) -> api::Result<DndStatus> {
                self.inner.dnd_info(user).await
            }
            async fn self_dnd_info(&self) -> api::Result<DndStatus> {
                self.inner.self_dnd_info().await
            }
            async fn set_dnd_snooze(&self, minutes: u32) -> api::Result<DndStatus> {
                self.inner.set_dnd_snooze(minutes).await
            }
            async fn end_dnd_snooze(&self) -> api::Result<DndStatus> {
                self.inner.end_dnd_snooze().await
            }
        }

        impl FilesBackend for SavedFileBackend {
            async fn files(&self, filter: FilesFilter) -> api::Result<Vec<File>> {
                self.inner.files(filter).await
            }
            async fn upload_files(
                &self,
                channel: ChannelId,
                thread_ts: Option<Ts>,
                content: Option<MessageContent>,
                files: Vec<UploadFile>,
            ) -> api::Result<Vec<File>> {
                self.inner
                    .upload_files(channel, thread_ts, content, files)
                    .await
            }
            async fn files_info(&self, file_id: String) -> api::Result<File> {
                self.files_info_calls
                    .lock()
                    .expect("files_info_calls lock")
                    .push(file_id.clone());
                if self
                    .auth_expired_file
                    .lock()
                    .expect("auth_expired_file lock")
                    .as_deref()
                    == Some(file_id.as_str())
                {
                    return Err(ApiError::AuthExpired("token_revoked".into()));
                }
                Ok(File {
                    id: FileId::from(file_id.clone()),
                    name: Some(format!("{file_id}.pdf")),
                    ..Default::default()
                })
            }
        }

        impl CollabBackend for SavedFileBackend {
            async fn create_canvas(&self, channel: ChannelId) -> api::Result<String> {
                self.inner.create_canvas(channel).await
            }
        }

        impl HuddleBackend for SavedFileBackend {}

        let ch_msg = ChannelId::from("C01");
        let ts_msg = Ts::from("1700000001.000100");
        let ch_file = ChannelId::from("F04");
        let backend = SavedFileBackend::default();
        *backend.saved.lock().unwrap() = vec![
            SavedItem {
                channel: ch_msg.clone(),
                ts: ts_msg.clone(),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(10),
                message: None,
                file: None,
            },
            SavedItem {
                channel: ch_file.clone(),
                ts: Ts::new(String::new()),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(20),
                message: None,
                file: None,
            },
        ];
        backend.bodies.lock().unwrap().insert(
            ch_msg.clone(),
            vec![Message {
                ts: ts_msg.clone(),
                text: "hydrated saved msg".into(),
                ..Default::default()
            }],
        );

        let (_store, events, _rx) = fake_core_parts();
        let loaded = load_saved_items(&backend, &events).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded[0].message.as_ref().map(|m| m.text.as_str()),
            Some("hydrated saved msg")
        );
        assert!(loaded[1].message.is_none());

        let calls = backend.messages_list_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            vec![(ch_msg, vec![ts_msg])],
            "file items with empty ts must never be sent to messages.list"
        );
        assert_eq!(
            loaded[1].file.as_ref().map(|f| f.id.as_str()),
            Some("F04"),
            "F-prefixed saved file item must be hydrated via files.info"
        );

        // Non-`F` empty-ts items must be skipped, and `InProgress` `F...` items must be
        // prioritized ahead of completed/archived ones under `MAX_SAVED_FILE_HYDRATIONS`.
        let cap_backend = SavedFileBackend::default();
        let mut cap_items = Vec::new();
        // Non-`F` empty-ts entries (channel/DM/canvas-like ids) that must never hit `files.info`.
        for non_file_id in ["C_EMPTY_TS", "D_EMPTY_TS", "G_EMPTY_TS"] {
            cap_items.push(SavedItem {
                channel: ChannelId::from(non_file_id),
                ts: Ts::new(String::new()),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(1),
                message: None,
                file: None,
            });
        }
        // 20 archived/completed `F...` items listed BEFORE 10 `InProgress` `F...` items.
        for i in 0..20usize {
            cap_items.push(SavedItem {
                channel: ChannelId::from(format!("F_DONE_{i:02}")),
                ts: Ts::new(String::new()),
                state: if i % 2 == 0 {
                    SavedItemState::Completed
                } else {
                    SavedItemState::Archived
                },
                date_due: None,
                date_created: Some(100 + i as u64),
                message: None,
                file: None,
            });
        }
        for i in 0..10usize {
            cap_items.push(SavedItem {
                channel: ChannelId::from(format!("F_ACT_{i:02}")),
                ts: Ts::new(String::new()),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(200 + i as u64),
                message: None,
                file: None,
            });
        }
        *cap_backend.saved.lock().expect("saved lock") = cap_items;

        let cap_loaded = load_saved_items(&cap_backend, &events)
            .await
            .expect("load capped saved items");
        let file_calls = cap_backend
            .files_info_calls
            .lock()
            .expect("files_info_calls lock")
            .clone();
        assert_eq!(
            file_calls.len(),
            MAX_SAVED_FILE_HYDRATIONS,
            "files.info lookups must be capped at MAX_SAVED_FILE_HYDRATIONS"
        );
        assert!(
            file_calls.iter().all(|id| id.starts_with('F')),
            "non-F empty-ts items must never trigger files.info: {file_calls:?}"
        );
        for item in &cap_loaded {
            if !item.channel.as_str().starts_with('F') {
                assert!(item.file.is_none());
            } else if item.state == SavedItemState::InProgress {
                assert_eq!(
                    item.file.as_ref().map(|f| f.id.as_str()),
                    Some(item.channel.as_str()),
                    "every InProgress saved file item must be hydrated first under cap"
                );
            }
        }
        let hydrated_done = cap_loaded
            .iter()
            .filter(|it| it.channel.as_str().starts_with("F_DONE_") && it.file.is_some())
            .count();
        assert_eq!(
            hydrated_done,
            MAX_SAVED_FILE_HYDRATIONS - 10,
            "remaining cap slots after InProgress items should hydrate earlier non-InProgress files"
        );

        // Auth expiry from any concurrent `files.info` call must propagate cleanly.
        let auth_backend = SavedFileBackend::default();
        *auth_backend.saved.lock().expect("saved lock") = vec![
            SavedItem {
                channel: ChannelId::from("F_OK"),
                ts: Ts::new(String::new()),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(1),
                message: None,
                file: None,
            },
            SavedItem {
                channel: ChannelId::from("F_EXPIRED"),
                ts: Ts::new(String::new()),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: Some(2),
                message: None,
                file: None,
            },
        ];
        *auth_backend
            .auth_expired_file
            .lock()
            .expect("auth_expired_file lock") = Some("F_EXPIRED".to_owned());
        let auth_err = load_saved_items(&auth_backend, &events)
            .await
            .expect_err("auth expiry from files.info must propagate");
        assert!(auth_err.is_auth_expired());
    }

    #[tokio::test]
    async fn delayed_hydrate_snapshot_cannot_rewind_newer_local_or_rtm_last_read() {
        use crate::api::UserBoot;
        use crate::client::regression_test_support::{RegressionBackend, new_core};
        use crate::types::Conversation;
        use crate::types::conversation::{Latest, TopicPurpose};

        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let d1 = ChannelId::from("D1");
        let t100 = Ts::from("1700000100.000100");
        let t200 = Ts::from("1700000200.000100");

        let backend = RegressionBackend::default();
        {
            let mut st = backend.state.lock().unwrap();
            st.user_boot = Some(UserBoot {
                channels: vec![Conversation {
                    id: c1.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    topic: Some(TopicPurpose {
                        value: "fresh topic".into(),
                        ..Default::default()
                    }),
                    last_read: Some(t100.clone()),
                    unread_count: Some(5),
                    unread_count_display: Some(5),
                    latest: Some(Latest::Ts(t200.clone())),
                    ..Default::default()
                }],
                ..Default::default()
            });
            st.dm_list = Some(vec![Conversation {
                id: d1.clone(),
                is_im: true,
                last_read: Some(t100),
                unread_count: Some(3),
                unread_count_display: Some(3),
                latest: Some(Latest::Ts(t200.clone())),
                ..Default::default()
            }]);
        }

        let (mut core, store, _rx) = new_core(backend).await;
        {
            let mut s = store.lock().unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    last_read: Some(t200.clone()),
                    unread_count: Some(0),
                    unread_count_display: Some(0),
                    latest: Some(Latest::Ts(t200.clone())),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: d1.clone(),
                    is_im: true,
                    last_read: Some(t200.clone()),
                    unread_count: Some(0),
                    unread_count_display: Some(0),
                    latest: Some(Latest::Ts(t200.clone())),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        core.hydrate().await;

        {
            let s = store.lock().unwrap();
            let stored_c1 = s.conversation(&ws, &c1).unwrap().unwrap();
            assert_eq!(
                stored_c1.last_read,
                Some(t200.clone()),
                "delayed userBoot snapshot must not rewind newer SQLite last_read"
            );
            assert_eq!(stored_c1.unread_count, Some(0));
            assert_eq!(stored_c1.unread_count_display, Some(0));
            assert_eq!(
                stored_c1.topic.as_ref().map(|t| t.value.as_str()),
                Some("fresh topic"),
                "non-read metadata from userBoot must still merge"
            );

            let stored_d1 = s.conversation(&ws, &d1).unwrap().unwrap();
            assert_eq!(
                stored_d1.last_read,
                Some(t200),
                "delayed client.dms snapshot must not rewind newer SQLite last_read"
            );
            assert_eq!(stored_d1.unread_count, Some(0));
            assert_eq!(stored_d1.unread_count_display, Some(0));
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn in_flight_mark_unread_survives_overlapping_boot_ims_and_dm_list() {
        use crate::api::{
            self, ActivityEntry, ActivityFeed, ActivityFeedFilter, ChannelBookmark, FilesFilter,
            MessageContent, Page, PinnedItem, PostedMessage, SavedItem, ScheduledMessage,
            ScheduledMessageCreated, SectionCreated, ThreadsView, UploadFile, UserBoot,
        };
        use crate::backend::{
            ChannelsBackend, CollabBackend, FilesBackend, HuddleBackend, MessagingBackend,
            UsersBackend, WorkspaceBackend,
        };
        use crate::types::conversation::{Latest, TopicPurpose};
        use crate::types::{
            ChannelSection, Conversation, DndStatus, File, Team, User, UserPresence,
        };

        #[derive(Clone, Default)]
        struct GatedHydrateBackend {
            inner: FakeBackend,
            boot: Arc<Mutex<Option<UserBoot>>>,
            dms: Arc<Mutex<Option<Vec<Conversation>>>>,
            boot_entered: Arc<tokio::sync::Notify>,
            boot_release: Arc<tokio::sync::Notify>,
        }

        impl WorkspaceBackend for GatedHydrateBackend {
            async fn user_boot(&self) -> api::Result<UserBoot> {
                self.boot_entered.notify_one();
                self.boot_release.notified().await;
                let boot = { self.boot.lock().expect("boot lock").clone() };
                if let Some(boot) = boot {
                    return Ok(boot);
                }
                self.inner.user_boot().await
            }
            async fn counts(&self) -> api::Result<ClientCounts> {
                self.inner.counts().await
            }
            async fn users(&self) -> api::Result<Vec<User>> {
                self.inner.users().await
            }
            async fn channel_sections(&self) -> api::Result<Vec<ChannelSection>> {
                self.inner.channel_sections().await
            }
            async fn custom_emoji(&self) -> api::Result<HashMap<String, String>> {
                self.inner.custom_emoji().await
            }
            async fn dm_list(&self) -> api::Result<Vec<Conversation>> {
                let dms = { self.dms.lock().expect("dms lock").clone() };
                if let Some(dms) = dms {
                    return Ok(dms);
                }
                self.inner.dm_list().await
            }
            async fn channel_memberships(&self) -> api::Result<Vec<Conversation>> {
                self.inner.channel_memberships().await
            }
            async fn team_info(&self, team: TeamId) -> api::Result<Team> {
                self.inner.team_info(team).await
            }
        }

        impl MessagingBackend for GatedHydrateBackend {
            async fn history_page(
                &self,
                channel: ChannelId,
                latest: Option<Ts>,
                cursor: Option<String>,
            ) -> api::Result<Page<Message>> {
                self.inner.history_page(channel, latest, cursor).await
            }
            async fn replies_page(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                cursor: Option<String>,
            ) -> api::Result<Page<Message>> {
                self.inner.replies_page(channel, thread_ts, cursor).await
            }
            async fn messages_list(
                &self,
                ids: Vec<(ChannelId, Vec<Ts>)>,
            ) -> api::Result<HashMap<ChannelId, Vec<Message>>> {
                self.inner.messages_list(ids).await
            }
            async fn latest_message(&self, channel: ChannelId) -> api::Result<Option<Message>> {
                self.inner.latest_message(channel).await
            }
            async fn recent_history(
                &self,
                channel: ChannelId,
                limit: u32,
            ) -> api::Result<Vec<Message>> {
                self.inner.recent_history(channel, limit).await
            }
            async fn post_message(
                &self,
                channel: ChannelId,
                content: MessageContent,
                thread_ts: Option<Ts>,
                broadcast: bool,
                client_msg_id: Option<String>,
            ) -> api::Result<PostedMessage> {
                self.inner
                    .post_message(channel, content, thread_ts, broadcast, client_msg_id)
                    .await
            }
            async fn add_reaction(
                &self,
                channel: ChannelId,
                ts: Ts,
                name: String,
            ) -> api::Result<()> {
                self.inner.add_reaction(channel, ts, name).await
            }
            async fn remove_reaction(
                &self,
                channel: ChannelId,
                ts: Ts,
                name: String,
            ) -> api::Result<()> {
                self.inner.remove_reaction(channel, ts, name).await
            }
            async fn threads_view(&self) -> api::Result<ThreadsView> {
                self.inner.threads_view().await
            }
            async fn activity_feed(
                &self,
                cursor: Option<String>,
                filter: ActivityFeedFilter,
            ) -> api::Result<ActivityFeed> {
                self.inner.activity_feed(cursor, filter).await
            }
            async fn activity_mark_read(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_mark_read(entries).await
            }
            async fn activity_mark_unread(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_mark_unread(entries).await
            }
            async fn activity_archive(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
                self.inner.activity_archive(entries).await
            }
            async fn mark_read(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
                self.inner.mark_read(channel, ts).await
            }
            async fn mark_thread_read(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                ts: Ts,
            ) -> api::Result<()> {
                self.inner.mark_thread_read(channel, thread_ts, ts).await
            }
            async fn mark_all_read(&self) -> api::Result<()> {
                self.inner.mark_all_read().await
            }
            async fn set_thread_subscribed(
                &self,
                channel: ChannelId,
                thread_ts: Ts,
                last_read: Ts,
                subscribed: bool,
            ) -> api::Result<()> {
                self.inner
                    .set_thread_subscribed(channel, thread_ts, last_read, subscribed)
                    .await
            }
            async fn pins(&self, channel: ChannelId) -> api::Result<Vec<PinnedItem>> {
                self.inner.pins(channel).await
            }
            async fn set_pinned(
                &self,
                channel: ChannelId,
                ts: Ts,
                pinned: bool,
            ) -> api::Result<()> {
                self.inner.set_pinned(channel, ts, pinned).await
            }
            async fn bookmarks(&self, channel: ChannelId) -> api::Result<Vec<ChannelBookmark>> {
                self.inner.bookmarks(channel).await
            }
            async fn add_bookmark(
                &self,
                channel: ChannelId,
                title: String,
                url: String,
            ) -> api::Result<()> {
                self.inner.add_bookmark(channel, title, url).await
            }
            async fn schedule_message(
                &self,
                channel: ChannelId,
                post_at: u64,
                content: MessageContent,
                thread_ts: Option<Ts>,
            ) -> api::Result<ScheduledMessageCreated> {
                self.inner
                    .schedule_message(channel, post_at, content, thread_ts)
                    .await
            }
            async fn scheduled_messages(&self) -> api::Result<Vec<ScheduledMessage>> {
                self.inner.scheduled_messages().await
            }
            async fn delete_scheduled_message(
                &self,
                channel: ChannelId,
                scheduled_message_id: String,
            ) -> api::Result<()> {
                self.inner
                    .delete_scheduled_message(channel, scheduled_message_id)
                    .await
            }
            async fn drafts_list(&self) -> api::Result<Vec<crate::api::CloudDraft>> {
                self.inner.drafts_list().await
            }
            async fn saved_list(&self, filter: &'static str) -> api::Result<Vec<SavedItem>> {
                self.inner.saved_list(filter).await
            }
        }

        impl ChannelsBackend for GatedHydrateBackend {
            async fn conversation_info(&self, channel: ChannelId) -> api::Result<Conversation> {
                self.inner.conversation_info(channel).await
            }
            async fn conversation_members(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
                self.inner.conversation_members(channel).await
            }
            async fn leave_conversation(&self, channel: ChannelId) -> api::Result<()> {
                self.inner.leave_conversation(channel).await
            }
            async fn move_channel(
                &self,
                insert: Option<(String, ChannelId)>,
                remove: Option<(String, ChannelId)>,
            ) -> api::Result<()> {
                self.inner.move_channel(insert, remove).await
            }
            async fn join_conversation(&self, channel: ChannelId) -> api::Result<Conversation> {
                self.inner.join_conversation(channel).await
            }
            async fn set_topic(
                &self,
                channel: ChannelId,
                topic: String,
            ) -> api::Result<Conversation> {
                self.inner.set_topic(channel, topic).await
            }
            async fn set_purpose(
                &self,
                channel: ChannelId,
                purpose: String,
            ) -> api::Result<Conversation> {
                self.inner.set_purpose(channel, purpose).await
            }
            async fn channel_managers(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
                self.inner.channel_managers(channel).await
            }
            async fn open_dm(&self, users: Vec<UserId>) -> api::Result<Conversation> {
                self.inner.open_dm(users).await
            }
            async fn create_section(&self, name: String) -> api::Result<SectionCreated> {
                self.inner.create_section(name).await
            }
            async fn rename_section(
                &self,
                section: String,
                name: String,
                emoji: String,
            ) -> api::Result<()> {
                self.inner.rename_section(section, name, emoji).await
            }
            async fn delete_section(&self, section: String) -> api::Result<()> {
                self.inner.delete_section(section).await
            }
            async fn set_starred(&self, channel: ChannelId, starred: bool) -> api::Result<()> {
                self.inner.set_starred(channel, starred).await
            }
            async fn create_channel(
                &self,
                name: String,
                is_private: bool,
            ) -> api::Result<Conversation> {
                self.inner.create_channel(name, is_private).await
            }
        }

        impl UsersBackend for GatedHydrateBackend {
            async fn user_info(&self, user: UserId) -> api::Result<User> {
                self.inner.user_info(user).await
            }
            async fn user_presence(&self, user: UserId) -> api::Result<UserPresence> {
                self.inner.user_presence(user).await
            }
            async fn set_notification_pref(
                &self,
                channel: ChannelId,
                name: &'static str,
                value: &'static str,
            ) -> api::Result<()> {
                self.inner.set_notification_pref(channel, name, value).await
            }
            async fn dnd_info(&self, user: UserId) -> api::Result<DndStatus> {
                self.inner.dnd_info(user).await
            }
            async fn self_dnd_info(&self) -> api::Result<DndStatus> {
                self.inner.self_dnd_info().await
            }
            async fn set_dnd_snooze(&self, minutes: u32) -> api::Result<DndStatus> {
                self.inner.set_dnd_snooze(minutes).await
            }
            async fn end_dnd_snooze(&self) -> api::Result<DndStatus> {
                self.inner.end_dnd_snooze().await
            }
        }

        impl FilesBackend for GatedHydrateBackend {
            async fn files(&self, filter: FilesFilter) -> api::Result<Vec<File>> {
                self.inner.files(filter).await
            }
            async fn upload_files(
                &self,
                channel: ChannelId,
                thread_ts: Option<Ts>,
                content: Option<MessageContent>,
                files: Vec<UploadFile>,
            ) -> api::Result<Vec<File>> {
                self.inner
                    .upload_files(channel, thread_ts, content, files)
                    .await
            }
        }

        impl CollabBackend for GatedHydrateBackend {
            async fn create_canvas(&self, channel: ChannelId) -> api::Result<String> {
                self.inner.create_canvas(channel).await
            }
        }

        impl HuddleBackend for GatedHydrateBackend {}

        let ws = TeamId::from("T1");
        let d1 = ChannelId::from("D1");
        let t50 = Ts::from("1700000050.000100");
        let t200 = Ts::from("1700000200.000100");

        let backend = GatedHydrateBackend::default();
        {
            *backend.boot.lock().expect("boot lock") = Some(UserBoot {
                ims: vec![Conversation {
                    id: d1.clone(),
                    is_im: true,
                    last_read: Some(t200.clone()),
                    unread_count: Some(0),
                    unread_count_display: Some(0),
                    latest: Some(Latest::Ts(t200.clone())),
                    ..Default::default()
                }],
                ..Default::default()
            });
            *backend.dms.lock().expect("dms lock") = Some(vec![Conversation {
                id: d1.clone(),
                is_im: true,
                topic: Some(TopicPurpose {
                    value: "fresh dm topic".into(),
                    ..Default::default()
                }),
                last_read: Some(t200.clone()),
                unread_count: Some(0),
                unread_count_display: Some(0),
                latest: Some(Latest::Ts(t200.clone())),
                ..Default::default()
            }]);
        }

        let (store, events, _rx) = fake_core_parts();
        let (media_tx, _media_rx) = futures::channel::mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
        let mut core = Core::new(
            backend.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        {
            store
                .lock()
                .expect("store lock")
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: d1.clone(),
                        is_im: true,
                        last_read: Some(t200.clone()),
                        unread_count: Some(0),
                        unread_count_display: Some(0),
                        latest: Some(Latest::Ts(t200)),
                        ..Default::default()
                    },
                )
                .expect("seed DM");
        }

        // Start hydration and wait until `pre_hydrate_read_states` has been captured and
        // `user_boot` + `dm_list` are in flight.
        let hydrated = core.spawn_hydrate();
        backend.boot_entered.notified().await;

        // While both `boot.ims` and `dm_list` are in flight, apply an in-flight Mark Unread
        // rewinding D1 to T50 (`stored < fresh`).
        {
            let mut s = store.lock().expect("store lock");
            crate::reducer::update_conversation_last_read(&mut s, &ws, &d1, t50.clone(), None)
                .expect("apply in-flight mark unread");
        }

        // Release hydration: neither `boot.ims` nor the subsequent `dm_list` merge may clobber
        // the in-flight rewind to T50.
        backend.boot_release.notify_one();
        hydrated.await;

        {
            let s = store.lock().expect("store lock");
            let stored_d1 = s
                .conversation(&ws, &d1)
                .expect("read DM")
                .expect("DM exists");
            assert_eq!(
                stored_d1.last_read,
                Some(t50),
                "in-flight Mark Unread must survive both boot.ims and overlapping dm_list"
            );
            assert_eq!(stored_d1.unread_count_display, None);
            assert_eq!(
                stored_d1.topic.as_ref().map(|t| t.value.as_str()),
                Some("fresh dm topic"),
                "non-read metadata from dm_list must still merge"
            );
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn hydrate_missing_dm_metadata_preserves_newer_stored_read_state() {
        use crate::client::regression_test_support::{RegressionBackend, new_core};
        use crate::types::Conversation;
        use crate::types::conversation::Latest;

        let ws = TeamId::from("T1");
        let d_stale = ChannelId::from("D_STALE");
        let peer = UserId::from("U_PEER");
        let t50 = Ts::from("1700000050.000100");
        let t100 = Ts::from("1700000100.000100");

        let backend = RegressionBackend::default();
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        {
            let store_hook = Arc::clone(&store);
            let ws_hook = ws.clone();
            let d_hook = d_stale.clone();
            let t100_hook = t100.clone();
            let mut st = backend.state.lock().expect("backend state lock");
            st.on_conversation_info = Some(Arc::new(move || {
                // Simulate a concurrent RTM/boot write seeding newer read state before
                // `conversations.info` returns its stale snapshot.
                store_hook
                    .lock()
                    .expect("store lock")
                    .upsert_conversation(
                        &ws_hook,
                        &Conversation {
                            id: d_hook.clone(),
                            is_im: true,
                            last_read: Some(t100_hook.clone()),
                            unread_count: Some(0),
                            unread_count_display: Some(0),
                            latest: Some(Latest::Ts(t100_hook.clone())),
                            ..Default::default()
                        },
                    )
                    .expect("seed newer DM read state");
            }));
            st.info_response = Some(Conversation {
                id: d_stale.clone(),
                is_im: true,
                user: Some(peer.clone()),
                last_read: Some(t50.clone()),
                unread_count: Some(3),
                unread_count_display: Some(3),
                latest: Some(Latest::Ts(t50)),
                ..Default::default()
            });
        }

        hydrate_missing_dm_metadata(
            core.ctx(),
            Arc::clone(&core.conversations_asked),
            vec![d_stale.clone()],
        )
        .await
        .expect("hydrate_missing_dm_metadata succeeded");

        {
            let s = store.lock().expect("store lock");
            let stored = s
                .conversation(&ws, &d_stale)
                .expect("read DM")
                .expect("DM stored");
            assert_eq!(
                stored.last_read,
                Some(t100),
                "stale DM hydration snapshot must not rewind newer last_read"
            );
            assert_eq!(stored.unread_count, Some(0));
            assert_eq!(stored.unread_count_display, Some(0));
            assert_eq!(
                stored.user,
                Some(peer),
                "non-read DM metadata from conversations.info must still merge"
            );
            assert!(stored.is_open);
        }
        core.shutdown().await;
    }
}
