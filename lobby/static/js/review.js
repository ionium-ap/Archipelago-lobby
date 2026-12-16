// The review tab of a room: what the filters flag in its YAMLs, the filters, and their editor.
// Everything comes from /api/room/<id>/review, which is loaded again after every change.
"use strict";

(() => {
    const root = document.getElementById("review");
    const roomId = root.dataset.roomId;
    // The games of the lobby's index, which the page comes with, for the filter editor
    const indexGames = [...document.querySelectorAll("#rf-games option")].map((o) => o.value);
    const api = `/api/room/${roomId}/review`;

    const SEVERITY_RANK = { info: 0, warning: 1, error: 2 };

    // Which check types a condition can use, and what they need besides the option
    const CHECKS = [
        { type: "truthy", label: "is on" },
        { type: "not_truthy", label: "is off" },
        { type: "equals", label: "equals", value: "text" },
        { type: "not_equals", label: "doesn't equal", value: "text" },
        { type: "greater_than", label: "is more than", value: "number" },
        { type: "less_than", label: "is less than", value: "number" },
        { type: "range", label: "is between", value: "range" },
        { type: "contains", label: "contains", value: "text" },
        { type: "not_contains", label: "doesn't contain", value: "text" },
        { type: "regex", label: "matches the regex", value: "pattern" },
        { type: "not_regex", label: "doesn't match the regex", value: "pattern" },
        { type: "count", label: "has a number of entries that", value: "count" },
        { type: "exists", label: "is set" },
        { type: "not_exists", label: "isn't set" },
    ];
    // What the number of entries of `count` can be compared with
    const COUNT_CHECKS = ["equals", "not_equals", "greater_than", "less_than", "range"];

    const GROUPS = [
        { type: "check", label: "Option" },
        { type: "and", label: "All of" },
        { type: "or", label: "Any of" },
        { type: "at_least", label: "At least" },
        { type: "not", label: "Not" },
        { type: "expression", label: "Expression" },
        { type: "locations", label: "Location count" },
    ];

    let state = { builtins: [], filters: [], yamls: [] };
    // Whether `state` is the server's yet, and not the empty one the page starts with
    let loadedOnce = false;

    // == Helpers ==

    function el(tag, props = {}, ...children) {
        const elmt = document.createElement(tag);
        for (const [key, value] of Object.entries(props)) {
            if (value === undefined || value === null || value === false) {
                continue;
            }
            if (key === "class") {
                elmt.className = value;
            } else if (key === "text") {
                elmt.textContent = value;
            } else if (key.startsWith("on")) {
                elmt.addEventListener(key.slice(2), value);
            } else if (key in elmt && typeof value !== "string") {
                elmt[key] = value;
            } else {
                elmt.setAttribute(key, value === true ? "" : value);
            }
        }
        for (const child of children.flat()) {
            if (child !== null && child !== undefined && child !== false) {
                elmt.append(child);
            }
        }
        return elmt;
    }

    async function request(method, url, body, { keepalive = false } = {}) {
        // `keepalive` lets the request finish when the page is closed
        const options = { method, headers: {}, keepalive };
        if (body !== undefined) {
            options.headers["Content-Type"] = "application/json";
            options.body = typeof body === "string" ? body : JSON.stringify(body);
        }
        const response = await fetch(url, options);
        if (!response.ok) {
            const text = await response.text().catch(() => "");
            throw new Error(text || `${response.status} ${response.statusText}`);
        }
        const type = response.headers.get("content-type") || "";
        return type.includes("json") ? response.json() : null;
    }

    function notify(message, kind = "error") {
        const messages = document.getElementById("messages");
        const elmt = el("pre", { class: kind, text: message });
        messages.append(elmt);
        setTimeout(() => elmt.remove(), 6000);
    }

    // Runs a change, then shows the tab as it is after it. Changes run one after the other,
    // each after the reload of the one before, so that a change made from what the page
    // shows is made from what the server has. `reload` is `load`, or `loadStatus` for a
    // change that can't change what the filters flag.
    let changes = Promise.resolve();
    function change(action, reload = load) {
        changes = changes.then(async () => {
            try {
                await action();
            } catch (e) {
                notify(e.message);
            }
            await reload();
        });
        return changes;
    }

    function formatTime(naive) {
        const time = Date.parse(naive + "Z");
        if (isNaN(time)) {
            return naive;
        }
        return new Intl.DateTimeFormat("default", { dateStyle: "medium", timeStyle: "short" }).format(time);
    }

    function severityChip(severity) {
        return el("span", { class: `review-severity review-severity-${severity}`, text: severity });
    }

    // Only the latest load is shown: an earlier one coming back after it has older state
    let latestLoad = 0;
    async function load() {
        const thisLoad = ++latestLoad;
        let loaded;
        try {
            loaded = await request("GET", api);
        } catch (e) {
            if (thisLoad === latestLoad) {
                notify("Couldn't load the review: " + e.message);
            }
            return;
        }
        if (thisLoad !== latestLoad) {
            return;
        }
        state = loaded;
        loadedOnce = true;
        render();
    }

    // Reloads only what reviewers made of each YAML and how much they said about it, which
    // is all that a mark or a comment changes, without the server running the filters again.
    // A YAML that was added, deleted or edited since the filters ran on it needs them run
    // again, so that takes a full reload.
    async function loadStatus() {
        const thisLoad = ++latestLoad;
        let loaded;
        try {
            loaded = await request("GET", `${api}/status`);
        } catch (e) {
            if (thisLoad === latestLoad) {
                notify("Couldn't load the review: " + e.message);
            }
            return;
        }
        if (thisLoad !== latestLoad) {
            return;
        }
        const unchanged = loaded.yamls.length === state.yamls.length
            && loaded.yamls.every((yaml, i) => yaml.id === state.yamls[i].id
                && yaml.content_sha256 === state.yamls[i].content_sha256);
        if (!unchanged) {
            await load();
            return;
        }
        loaded.yamls.forEach((yaml, i) => {
            state.yamls[i].mark = yaml.mark;
            state.yamls[i].comment_count = yaml.comment_count;
        });
        render();
    }

    function render() {
        renderResults();
        renderCustomFilters();
        renderBuiltins();

        const enabled = state.builtins.filter((b) => b.enabled).length
            + state.filters.filter((f) => f.enabled && !f.error).length;
        document.getElementById("review-tab-count-filters").textContent = `(${enabled} on)`;
    }

    // == Tabs ==

    // The section shown is the one in the URL's hash, so that links and the back button work
    const SECTIONS = ["yamls", "filters"];

    function currentSection() {
        const hash = location.hash.slice(1);
        return SECTIONS.includes(hash) ? hash : "yamls";
    }

    function showSection() {
        const section = currentSection();
        for (const name of SECTIONS) {
            document.getElementById(`review-section-${name}`).hidden = name !== section;
        }
        for (const link of root.querySelectorAll(".review-tabs a")) {
            const selected = link.dataset.tab === section;
            link.classList.toggle("selected", selected);
            link.setAttribute("aria-selected", selected);
        }
    }

    window.addEventListener("hashchange", showSection);
    showSection();

    const highlightListeners = new WeakMap();

    // Shows the filter that raised a flag: its row in the filters, and its editor when it's
    // one of the room's
    function goToFilter(flag) {
        if (location.hash !== "#filters") {
            location.hash = "filters";
        }
        showSection();

        const selector = flag.builtin
            ? `tr[data-builtin-id="${CSS.escape(flag.filter_id)}"]`
            : `tr[data-filter-id="${CSS.escape(flag.filter_id)}"]`;
        const row = root.querySelector(selector);
        if (row) {
            row.scrollIntoView({ block: "center" });
            // The listeners of a highlight that's still playing would end this one
            highlightListeners.get(row)?.abort();
            row.classList.remove("review-highlight");
            // Restarts the animation when the same row is highlighted again
            void row.offsetWidth;
            row.classList.add("review-highlight");
            // Left on, the animation would play again whenever the tab is shown again
            const listeners = new AbortController();
            highlightListeners.set(row, listeners);
            const clear = () => {
                row.classList.remove("review-highlight");
                listeners.abort();
            };
            row.addEventListener("animationend", clear, { signal: listeners.signal });
            row.addEventListener("animationcancel", clear, { signal: listeners.signal });
        }

        if (!flag.builtin) {
            const entry = state.filters.find((f) => String(f.id) === flag.filter_id);
            if (entry) {
                openEditor(entry);
            }
        }
    }

    // == Results ==

    const search = document.getElementById("review-search");
    const onlyFlagged = document.getElementById("review-only-flagged");
    const minSeverity = document.getElementById("review-min-severity");
    const statusFilter = document.getElementById("review-status-filter");
    const locationsMin = document.getElementById("review-locations-min");
    const locationsMax = document.getElementById("review-locations-max");
    for (const input of [search, onlyFlagged, minSeverity, statusFilter, locationsMin, locationsMax]) {
        input.addEventListener("input", renderResults);
    }

    // Looking for YAMLs by their review status is also looking for the ones without flags: a
    // YAML that was fixed after it needed changes has none left
    function syncOnlyFlagged() {
        const overridden = statusFilter.value !== "";
        onlyFlagged.disabled = overridden;
        onlyFlagged.closest("label").classList.toggle("review-option-disabled", overridden);
        onlyFlagged.closest("label").title = overridden
            ? "Doesn't apply while looking for YAMLs by their review status"
            : "";
    }
    statusFilter.addEventListener("input", syncOnlyFlagged);
    syncOnlyFlagged();

    const STATUS_LABELS = { ok: "OK", needs_changes: "Needs changes" };

    // Where a YAML is in its review: "unreviewed", "ok", "needs_changes", or "changed" for a
    // YAML whose content changed since it was marked
    function reviewState(yaml) {
        if (!yaml.mark) {
            return "unreviewed";
        }
        return yaml.mark.changed ? "changed" : yaml.mark.status;
    }

    // Whether a YAML is done with: marked OK, and not changed since
    function isDone(yaml) {
        return reviewState(yaml) === "ok";
    }

    function shownFlags(yaml) {
        const min = SEVERITY_RANK[minSeverity.value];
        // A filter that couldn't be evaluated is always shown, it needs fixing
        return yaml.flags.filter((f) => f.outcome === "error" || SEVERITY_RANK[f.severity] >= min);
    }

    function worstRank(flags, yaml, membership) {
        if (yaml.parse_error) {
            return 3;
        }
        const severities = [...flags, membership].filter(Boolean).map((f) => SEVERITY_RANK[f.severity]);
        return Math.max(-1, ...severities);
    }

    // == Discord membership ==

    // What the Discord bot found about a YAML's owner that's flagged, by its status. A member
    // isn't flagged, and why the bot couldn't check is said once for the room, above the table.
    const MEMBERSHIP_FLAGS = {
        not_member: {
            severity: "error",
            text: "Not in the Discord server",
            detail: "The uploader isn't a member of the room's Discord server.",
        },
        pending: {
            severity: "warning",
            text: "Hasn't passed screening",
            detail: "The uploader joined the room's Discord server, but hasn't passed its membership screening yet.",
        },
    };

    // The membership flag of a YAML, if it has one that's shown
    function membershipFlag(yaml) {
        const flag = MEMBERSHIP_FLAGS[yaml.membership?.status];
        if (!flag || SEVERITY_RANK[flag.severity] < SEVERITY_RANK[minSeverity.value]) {
            return null;
        }
        return flag;
    }

    function membershipElement(yaml, flag) {
        return el("span", {
            class: `review-flag review-flag-${flag.severity}`,
            title: `${flag.detail}\nChecked ${formatTime(yaml.membership.checked_at)}.`,
            text: flag.text,
        });
    }

    // Says which YAMLs the Discord bot hasn't checked the owners of, and why, for a room with a
    // Discord server. Why it couldn't check is about the room, not about a YAML.
    function renderMembership() {
        const box = document.getElementById("review-membership");
        const count = (status) => state.yamls.filter((y) => (y.membership?.status ?? null) === status).length;
        const lines = [];
        if (state.checks_membership) {
            if (count("bot_not_in_guild")) {
                lines.push(el("p", {
                    class: "review-membership-problem",
                    text: "The lobby's Discord bot isn't in this room's Discord server, so it can't "
                        + "check who's in it. Someone who manages the server has to add the bot.",
                }));
            }
            if (count("author_not_in_guild")) {
                lines.push(el("p", {
                    class: "review-membership-problem",
                    text: "The room's owner isn't in this room's Discord server, so the lobby's Discord "
                        + "bot doesn't say who's in it.",
                }));
            }
            const unchecked = count(null);
            if (unchecked) {
                const yamls = unchecked === 1 ? "1 YAML hasn't" : `${unchecked} YAMLs haven't`;
                lines.push(el("p", {
                    text: `${yamls} been checked against the room's Discord server yet. The lobby's `
                        + "Discord bot checks new YAMLs within a few minutes.",
                }));
            }
        }

        box.hidden = lines.length === 0;
        box.replaceChildren(...lines);
    }

    // == Location counts ==

    // How many locations a YAML has in each game it can roll, as validation counted them: one
    // roll of its options. Empty when it wasn't counted.
    function locationCounts(yaml) {
        return Object.values(yaml.location_counts ?? {});
    }

    // The most a YAML can have, for sorting and the room's total. -1 when it wasn't counted.
    function mostLocations(yaml) {
        return Math.max(-1, ...locationCounts(yaml));
    }

    const formatCount = (count) => count.toLocaleString();

    // What Archipelago will call the slot, set apart when that isn't the name as written
    function slotNameCell(yaml) {
        if (yaml.slot_name === yaml.player_name) {
            return el("td", { text: yaml.slot_name });
        }
        return el("td", {
            class: "slot-name-differs",
            title: `Written as ${yaml.player_name}`,
            text: yaml.slot_name,
        });
    }

    function locationCell(yaml) {
        const counts = Object.entries(yaml.location_counts ?? {});
        if (counts.length === 0) {
            return el("td", {
                class: "shrink review-number review-uncounted",
                text: "?",
                title: "Not counted: the YAML wasn't validated, didn't pass, or was validated before the lobby counted locations",
            });
        }
        const values = counts.map(([, count]) => count);
        const fewest = Math.min(...values);
        const most = Math.max(...values);
        return el("td", {
            class: "shrink review-number",
            text: fewest === most ? formatCount(most) : `${formatCount(fewest)} to ${formatCount(most)}`,
            // A YAML that can roll several games says which has how many
            title: counts.length > 1
                ? counts.map(([game, count]) => `${game}: ${formatCount(count)}`).join("\n")
                : null,
        });
    }

    // A bound of the range of the toolbar, null when it's empty
    function locationBound(input) {
        if (input.value.trim() === "") {
            return null;
        }
        const value = Number(input.value);
        return Number.isFinite(value) ? value : null;
    }

    // Whether a game the YAML can roll has a count in the range of the toolbar. A YAML that
    // wasn't counted isn't in a range, so it's left out while either bound is set.
    function inLocationRange(yaml) {
        const min = locationBound(locationsMin);
        const max = locationBound(locationsMax);
        if (min === null && max === null) {
            return true;
        }
        return locationCounts(yaml).some((count) => (min === null || count >= min) && (max === null || count <= max));
    }

    // The room's locations, for the summary: the most each counted YAML can have
    function locationSummary() {
        const counted = state.yamls.filter((yaml) => locationCounts(yaml).length > 0);
        if (counted.length === 0) {
            return "";
        }
        const total = counted.reduce((sum, yaml) => sum + mostLocations(yaml), 0);
        const upTo = counted.some((yaml) => locationCounts(yaml).length > 1) ? "up to " : "";
        const of = counted.length === state.yamls.length ? "" : ` in ${counted.length} of ${state.yamls.length} YAMLs`;
        return `, ${upTo}${formatCount(total)} locations${of}`;
    }

    // == Sorting ==

    // What's left to look at first, YAMLs marked OK last. The table is in this order unless a
    // reviewer sorts it by a column, and rows the column doesn't tell apart are too.
    function lookAtFirst(a, b) {
        return isDone(a.yaml) - isDone(b.yaml)
            || b.rank - a.rank
            || b.flags.length - a.flags.length
            || a.yaml.slot_name.localeCompare(b.yaml.slot_name);
    }

    const byText = (text) => (a, b) => text(a.yaml).localeCompare(text(b.yaml), undefined, { sensitivity: "base" });
    // What's left to do first
    const REVIEW_ORDER = { unreviewed: 0, changed: 1, needs_changes: 2, ok: 3 };
    // The columns the table can be sorted by, in ascending order
    const SORTS = {
        player: byText((y) => y.slot_name),
        game: byText((y) => y.games.join(", ")),
        // Fewest first, by the most a YAML can have. The ones not counted come first.
        locations: (a, b) => mostLocations(a.yaml) - mostLocations(b.yaml),
        owner: byText((y) => y.owner_name),
        // Oldest first. The times are ISO, which sort as text.
        uploaded: (a, b) => a.yaml.uploaded_at.localeCompare(b.yaml.uploaded_at),
        // Least severe first, then fewest
        flags: (a, b) => a.rank - b.rank || a.flags.length - b.flags.length,
        review: (a, b) => REVIEW_ORDER[reviewState(a.yaml)] - REVIEW_ORDER[reviewState(b.yaml)],
    };

    // Makes the headers of a table that have a sort key sort it. Clicking one sorts by it
    // ascending, then descending, then back to the table's own order. Returns what it's sorted
    // by, `key` being null for the table's own order, and calls `onchange` when that changes.
    function sortableColumns(table, onchange) {
        const sort = { key: null, dir: "asc", label: null };
        const headers = table.querySelectorAll("th[data-sort-key]");

        function sortBy(header) {
            const key = header.dataset.sortKey;
            if (sort.key !== key) {
                sort.key = key;
                sort.dir = "asc";
                sort.label = header.textContent.trim();
            } else if (sort.dir === "asc") {
                sort.dir = "desc";
            } else {
                sort.key = null;
                sort.label = null;
            }
            for (const other of headers) {
                other.querySelector(".sort-indicator")?.remove();
                other.removeAttribute("aria-sort");
                if (other.dataset.sortKey === sort.key) {
                    other.setAttribute("aria-sort", sort.dir === "asc" ? "ascending" : "descending");
                    other.append(el("i", { class: `fa sort-indicator fa-sort-${sort.dir === "asc" ? "up" : "down"}` }));
                }
            }
            onchange();
        }

        for (const header of headers) {
            header.addEventListener("click", () => sortBy(header));
            header.addEventListener("keydown", (e) => {
                // A held key repeats, which would cycle through the orders
                if ((e.key === "Enter" || e.key === " ") && !e.repeat) {
                    e.preventDefault();
                    sortBy(header);
                }
            });
        }
        return sort;
    }

    // Compares by the column `sort` is by, in its direction, or not at all for the table's own
    // order
    function compareBy(sort, sorts, a, b) {
        if (!sort.key) {
            return 0;
        }
        const compared = sorts[sort.key](a, b);
        return sort.dir === "asc" ? compared : -compared;
    }

    // Before the first load, the tables say they're loading
    const resultSort = sortableColumns(document.querySelector(".review-results"), () => {
        if (loadedOnce) {
            renderResults();
        }
    });

    // Why games have no options, as the server says (`GamesWithoutOptions`), in the order they're
    // shown. Those a reload can fix stand out.
    const OPTIONS_MISSING = [
        { key: "generating", reload: true, text: (games) => `The options of ${games} are being generated. Reload in a minute.` },
        { key: "unreadable", reload: true, text: (games) => `The options of ${games} couldn't be read. Reload to try again.` },
        { key: "failed", text: (games) => `The options of ${games} couldn't be generated. Will be retried later.` },
        { key: "unsupported_version", text: (games) => `The options of ${games} can't be looked up for this room's Archipelago version.` },
        { key: "disabled", text: (games) => `This room has no version of ${games} enabled.` },
        { key: "unknown", text: (games) => `The lobby doesn't know ${games}.` },
    ];

    // Says which games filters were evaluated on without their options, and what that changes.
    // Only while a filter is on, as it changes nothing otherwise.
    function renderOptionsMissing() {
        const box = document.getElementById("review-options-missing");
        const missing = state.games_without_options ?? {};
        const anyFilterOn = state.builtins.some((b) => b.enabled)
            || state.filters.some((f) => f.enabled && !f.error);
        const lines = OPTIONS_MISSING
            .filter(({ key }) => missing[key]?.length)
            .map(({ key, reload, text }) =>
                el("p", { class: reload ? "review-options-reload" : null, text: text(missing[key].join(", ")) }));

        box.hidden = !anyFilterOn || lines.length === 0;
        if (box.hidden) {
            box.replaceChildren();
            return;
        }
        // Each game once, as one can be in two lines when the room has it at two versions
        const games = new Set(OPTIONS_MISSING.flatMap(({ key }) => missing[key] ?? [])).size;
        const which = games === 1 ? "the above game" : `the above ${games} games`;
        box.replaceChildren(...lines, el("p", {
            text: `For ${which}, filters compare named values as written, so a name doesn't match `
                + "the number it stands for, and an expression doesn't match a YAML that leaves out "
                + "an option it uses.",
        }));
    }

    function renderResults() {
        const body = document.getElementById("review-results-body");
        const query = search.value.trim().toLowerCase();

        const rows = [];
        let flagged = 0;
        for (const yaml of state.yamls) {
            const flags = shownFlags(yaml);
            const membership = membershipFlag(yaml);
            const isFlagged = flags.length > 0 || yaml.parse_error || membership;
            if (isFlagged) {
                flagged++;
            }
            if (onlyFlagged.checked && !onlyFlagged.disabled && !isFlagged) {
                continue;
            }
            if (statusFilter.value && reviewState(yaml) !== statusFilter.value) {
                continue;
            }
            const haystack = [yaml.slot_name, yaml.player_name, yaml.owner_name, ...yaml.games].join(" ").toLowerCase();
            if (query && !haystack.includes(query)) {
                continue;
            }
            if (!inLocationRange(yaml)) {
                continue;
            }
            rows.push({ yaml, flags, membership, rank: worstRank(flags, yaml, membership) });
        }

        rows.sort((a, b) => compareBy(resultSort, SORTS, a, b) || lookAtFirst(a, b));

        renderOptionsMissing();
        renderMembership();

        const reviewed = state.yamls.filter((y) => y.mark && !y.mark.changed).length;
        document.getElementById("review-summary").textContent =
            `${flagged} of ${state.yamls.length} YAMLs flagged, ${reviewed} reviewed${locationSummary()}`;
        document.getElementById("review-tab-count-yamls").textContent =
            flagged ? `(${flagged} flagged)` : "";

        // The table is made again, the control that had focus is given it back
        const focused = body.contains(document.activeElement) ? document.activeElement : null;
        const focusedYaml = focused?.closest("tr")?.dataset.yamlId;
        const focusedControl = focused?.dataset.focus;

        body.replaceChildren();
        if (rows.length === 0) {
            const text = state.yamls.length === 0
                ? "There are no YAMLs in this room yet."
                : "No YAML matches.";
            body.append(el("tr", {}, el("td", { colspan: 8, text })));
            return;
        }

        for (const { yaml, flags, membership } of rows) {
            const flagCell = el("td", { class: "review-flag-list" });
            if (yaml.parse_error) {
                flagCell.append(el("span", {
                    class: "review-flag review-flag-error",
                    title: yaml.parse_error,
                    text: "Invalid YAML",
                }));
            }
            if (membership) {
                flagCell.append(membershipElement(yaml, membership));
            }
            for (const flag of flags) {
                flagCell.append(flagElement(flag));
            }

            body.append(el("tr", { "data-yaml-id": yaml.id, class: isDone(yaml) ? "review-done" : null },
                slotNameCell(yaml),
                el("td", { text: yaml.games.join(", ") }),
                locationCell(yaml),
                el("td", { text: yaml.owner_name, title: yaml.owner_id }),
                el("td", { class: "shrink", text: formatTime(yaml.uploaded_at) }),
                flagCell,
                el("td", { class: "shrink review-mark-cell" }, markControl(yaml)),
                el("td", { class: "shrink review-actions" },
                    el("a", {
                        href: `/room/${roomId}/download/${yaml.id}`,
                        text: "View",
                        "data-focus": "view",
                        onclick: (e) => { e.preventDefault(); showYaml(roomId, yaml.id, false); },
                    })),
            ));
        }

        if (focusedYaml && focusedControl) {
            focusControl(focusedYaml, focusedControl);
        }
    }

    // Focuses a control of a YAML's row, or its review status when that control is gone (the
    // "changed" button, once the mark is renewed)
    function focusControl(yamlId, control) {
        const row = document.querySelector(`#review-results-body tr[data-yaml-id="${CSS.escape(yamlId)}"]`);
        const target = row?.querySelector(`[data-focus="${control}"]`) ?? row?.querySelector('[data-focus="mark"]');
        target?.focus();
    }

    // Marks waiting to be sent, by YAML. A select is changed by the arrow keys too, one option
    // at a time, and saving each of them would move the row and send marks nobody chose: a
    // mark is sent once the select has been left alone for a moment, or is left.
    const pendingMarks = new Map();
    const MARK_DELAY_MS = 800;
    // Marks that were sent and aren't saved yet, by YAML: a reload in the meantime still shows
    // them as saving instead of the status the server had before
    const sendingMarks = new Map();

    function scheduleMark(yaml, status) {
        clearTimeout(pendingMarks.get(yaml.id)?.timer);
        const timer = setTimeout(() => sendMark(yaml.id), MARK_DELAY_MS);
        pendingMarks.set(yaml.id, { timer, status, sha256: yaml.content_sha256 });
    }

    function sendMark(yamlId, options) {
        const pending = pendingMarks.get(yamlId);
        if (!pending) {
            return;
        }
        clearTimeout(pending.timer);
        pendingMarks.delete(yamlId);
        markYaml(yamlId, pending.status, pending.sha256, options);
    }

    // Marks the version of the YAML the page has: the server refuses if it changed since.
    // `now` starts the request at once instead of after the changes before it, for when the
    // page may be going away: `keepalive` only carries a request that has started. The reload
    // after it still waits its turn.
    function markYaml(yamlId, status, sha256, { now = false } = {}) {
        const sending = { status };
        sendingMarks.set(yamlId, sending);
        const send = () => request("PUT", `${api}/yamls/${yamlId}/mark`,
            { status, content_sha256: sha256 }, { keepalive: true });
        const sent = now ? send() : null;
        // A failure is reported once `change` waits for it
        sent?.catch(() => {});
        change(async () => {
            try {
                await (sent ?? send());
            } finally {
                // Unless the YAML was marked again since
                if (sendingMarks.get(yamlId) === sending) {
                    sendingMarks.delete(yamlId);
                }
            }
        }, loadStatus);
    }

    // Marks waiting for the select to be left alone are sent as soon as the page may go away:
    // when it's hidden (another tab, or the browser minimised, which is also what comes
    // before closing it on phones) and when it's left
    function sendPendingMarks() {
        for (const yamlId of [...pendingMarks.keys()]) {
            sendMark(yamlId, { now: true });
        }
    }
    document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") {
            sendPendingMarks();
        }
    });
    window.addEventListener("pagehide", sendPendingMarks);

    // Shows a status that isn't saved yet the way it'll look once it is, marked as saving
    function showPendingMark(select, status) {
        select.value = status ?? "";
        select.className = `review-mark review-mark-${status ?? "none"}`;
        select.title = `${status ? STATUS_LABELS[status] : "Not reviewed"}, saving…`;
        select.closest(".review-mark-wrapper")?.classList.add("review-mark-saving");
    }

    // The review status of a YAML, the select that changes it, and its comments
    function markControl(yaml) {
        const select = el("select", {
            class: `review-mark review-mark-${yaml.mark ? yaml.mark.status : "none"}`,
            "aria-label": `Review status of ${yaml.slot_name}`,
        },
            el("option", { value: "", text: "Not reviewed", selected: !yaml.mark }),
            Object.entries(STATUS_LABELS).map(([value, text]) =>
                el("option", { value, text, selected: yaml.mark?.status === value })));
        select.dataset.focus = "mark";
        select.addEventListener("change", () => {
            const status = select.value || null;
            showPendingMark(select, status);
            scheduleMark(yaml, status);
        });
        select.addEventListener("blur", () => sendMark(yaml.id));

        const wrapper = el("div", { class: "review-mark-wrapper" }, select);
        if (yaml.mark) {
            const when = `${STATUS_LABELS[yaml.mark.status]} by ${yaml.mark.marked_by_name}, ${formatTime(yaml.mark.marked_at)}`;
            select.title = when;
            if (yaml.mark.changed) {
                // Choosing the same status in the select wouldn't send anything
                const status = yaml.mark.status;
                wrapper.append(el("button", {
                    type: "button",
                    class: "review-changed",
                    title: `The YAML was edited after it was marked ${when}. Click once you've looked at it again to keep it ${STATUS_LABELS[status]}.`,
                    "aria-label": `Changed since it was marked ${STATUS_LABELS[status]}: keep it ${STATUS_LABELS[status]}`,
                    "data-focus": "changed",
                    text: "changed",
                    onclick: () => {
                        showPendingMark(select, status);
                        markYaml(yaml.id, status, yaml.content_sha256);
                    },
                }));
            }
        }
        // A mark that's waiting to be sent, or sent and not saved yet, is what the select
        // shows, across reloads
        const unsaved = pendingMarks.get(yaml.id) ?? sendingMarks.get(yaml.id);
        if (unsaved) {
            showPendingMark(select, unsaved.status);
        }

        const comments = yaml.comment_count;
        wrapper.append(el("button", {
            type: "button",
            class: "review-comments-button",
            "data-focus": "comments",
            "aria-label": `${comments ? `Comments (${comments})` : "Comment"} on ${yaml.slot_name}`,
            text: comments ? `Comments (${comments})` : "Comment",
            onclick: () => openComments(yaml),
        }));
        return wrapper;
    }

    function flagElement(flag) {
        let text = flag.name;
        if (flag.game) {
            text += ` (${flag.game})`;
        }

        let cls, title;
        if (flag.outcome === "error") {
            cls = "review-flag review-flag-broken";
            title = flag.detail || "The filter couldn't be evaluated on this YAML";
            text = "Broken filter: " + text;
        } else {
            cls = `review-flag review-flag-${flag.severity}`;
            title = [flag.detail, describeFlag(flag)].filter(Boolean).join("\n");
        }
        title = [title, flag.builtin ? "Click to see the filter" : "Click to edit the filter"]
            .filter(Boolean).join("\n\n");

        return el("span", {
            class: cls + " review-flag-link",
            role: "button",
            tabindex: 0,
            title,
            text,
            onclick: () => goToFilter(flag),
            onkeydown: (e) => {
                if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    goToFilter(flag);
                }
            },
        });
    }

    function describeFlag(flag) {
        if (flag.builtin) {
            return state.builtins.find((b) => b.id === flag.filter_id)?.description;
        }
        return state.filters.find((f) => String(f.id) === flag.filter_id)?.filter.description;
    }

    // == Filter lists ==

    function toggle(checked, onchange, label) {
        return el("input", { type: "checkbox", checked, "aria-label": label, onchange });
    }

    function renderCustomFilters() {
        const body = document.getElementById("review-custom-body");
        body.replaceChildren();

        // The export only has the filters that can be read
        const unreadable = state.filters.filter((f) => f.error).length;
        const exportWarning = document.getElementById("review-export-warning");
        exportWarning.hidden = unreadable === 0;
        exportWarning.textContent = unreadable === 1
            ? "1 filter can't be read and won't be in the export. Fix it to include it."
            : `${unreadable} filters can't be read and won't be in the export. Fix them to include them.`;

        if (state.filters.length === 0) {
            body.append(el("tr", {}, el("td", {
                colspan: 6,
                text: "This room has no filters of its own yet. Make one, or import an export.",
            })));
            return;
        }

        // A column sort only changes what this page shows. The order the arrows change is the
        // room's, so they're off while the table is sorted by a column.
        const sorted = filterSort.key !== null;
        const reorderHint = sorted ? `Sorted by ${filterSort.label}: clear the sort to reorder` : null;
        const rows = state.filters.map((entry, index) => ({ entry, index }));
        rows.sort((a, b) => compareBy(filterSort, FILTER_SORTS, a.entry, b.entry) || a.index - b.index);

        rows.forEach(({ entry, index }) => {
            const filter = entry.filter;
            const nameCell = el("td", {},
                el("strong", { text: filter.name ?? "(unnamed)" }),
                filter.description && el("div", { class: "review-filter-description", text: filter.description }),
                entry.error && el("div", {
                    class: "review-filter-invalid",
                    text: "This filter can't be read, so it isn't used: " + entry.error,
                }),
            );

            const actions = el("td", { class: "shrink review-actions" },
                el("button", {
                    title: reorderHint ?? "Move up",
                    "aria-label": "Move up",
                    disabled: sorted || index === 0,
                    onclick: () => move(entry.id, -1),
                }, el("i", { class: "fa fa-arrow-up" })),
                el("button", {
                    title: reorderHint ?? "Move down",
                    "aria-label": "Move down",
                    disabled: sorted || index === state.filters.length - 1,
                    onclick: () => move(entry.id, 1),
                }, el("i", { class: "fa fa-arrow-down" })),
                el("button", { text: "Edit", onclick: () => openEditor(entry) }),
                // The server can't export a filter it can't read
                entry.error
                    ? el("button", {
                        disabled: true,
                        title: "This filter can't be read: fix it to export it",
                        text: "Export",
                    })
                    : el("a", {
                        class: "button-emulator",
                        href: `${api}/filters/${entry.id}/export`,
                        title: "Download this filter, in the format of the lobby's built-in filters",
                        text: "Export",
                    }),
                el("button", {
                    class: "cancel-button",
                    text: "Delete",
                    onclick: () => {
                        if (confirm(`Delete the filter "${filter.name}"?`)) {
                            change(() => request("DELETE", `${api}/filters/${entry.id}`));
                        }
                    },
                }),
            );

            body.append(el("tr", { class: entry.enabled ? null : "review-disabled", "data-filter-id": entry.id },
                el("td", { class: "shrink" }, toggle(entry.enabled, (e) => change(() =>
                    request("PUT", `${api}/filters/${entry.id}/enabled`, { enabled: e.target.checked })),
                    `Use ${filter.name}`)),
                nameCell,
                el("td", { text: filter.game || "Every game" }),
                el("td", { class: "shrink" }, severityChip(filter.severity)),
                el("td", { text: `${formatTime(entry.last_edited_at)} by ${entry.last_edited_by_name}` }),
                actions,
            ));
        });
    }

    // The columns the room's filters can be sorted by, in ascending order. Ties keep the room's
    // order.
    const FILTER_SORTS = {
        // The ones in use first
        on: (a, b) => b.enabled - a.enabled,
        name: (a, b) => (a.filter.name ?? "").localeCompare(b.filter.name ?? "", undefined, { sensitivity: "base" }),
        // "Every game" first
        game: (a, b) => (a.filter.game ?? "").localeCompare(b.filter.game ?? "", undefined, { sensitivity: "base" }),
        // Least severe first. A filter that can't be read may have none.
        severity: (a, b) => (SEVERITY_RANK[a.filter.severity] ?? -1) - (SEVERITY_RANK[b.filter.severity] ?? -1),
        // Oldest first. The times are ISO, which sort as text.
        edited: (a, b) => a.last_edited_at.localeCompare(b.last_edited_at),
    };
    const filterSort = sortableColumns(document.getElementById("review-custom-filters"), () => {
        if (loadedOnce) {
            renderCustomFilters();
        }
    });

    // The order is worked out when the change runs, from the filters as they are after the
    // changes before it, not as they were when the button was clicked
    function move(filterId, offset) {
        change(() => {
            const ids = state.filters.map((f) => f.id);
            const index = ids.indexOf(filterId);
            const target = index + offset;
            if (index === -1 || target < 0 || target >= ids.length) {
                return;
            }
            ids.splice(index, 1);
            ids.splice(target, 0, filterId);
            return request("PUT", `${api}/filter-order`, ids);
        });
    }

    function renderBuiltins() {
        const body = document.getElementById("review-builtin-body");
        body.replaceChildren();
        for (const builtin of state.builtins) {
            body.append(el("tr", { class: builtin.enabled ? null : "review-disabled", "data-builtin-id": builtin.id },
                el("td", { class: "shrink" }, toggle(builtin.enabled, (e) => change(() =>
                    request("PUT", `${api}/builtins/${encodeURIComponent(builtin.id)}/enabled`, { enabled: e.target.checked })),
                    `Use ${builtin.name}`)),
                el("td", {}, el("strong", { text: builtin.name })),
                el("td", { text: builtin.description }),
            ));
        }
    }

    // == Comments ==

    const commentsDialog = document.getElementById("review-comments");
    const commentsList = document.getElementById("review-comments-list");
    const commentsError = document.getElementById("review-comments-error");
    const newComment = document.getElementById("review-comment-new");
    const addCommentButton = document.getElementById("review-comment-add");
    // The YAML whose comments are open
    let commentsYaml = null;
    // Only the latest refresh of the comments is shown, like `load`
    let latestCommentsLoad = 0;
    // The text of the comments being edited, by ID, kept when the list is shown again
    const commentDrafts = new Map();
    // What was being written in the box for a new comment, by YAML, kept when the dialog is
    // closed
    const newCommentDrafts = new Map();

    function showCommentsError(message) {
        commentsError.textContent = message;
        commentsError.hidden = !message;
    }

    async function openComments(yaml) {
        if (commentsYaml?.id !== yaml.id) {
            commentDrafts.clear();
        }
        commentsYaml = yaml;
        document.getElementById("review-comments-title").textContent =
            `Comments on ${yaml.slot_name} (${yaml.games.join(", ")})`;
        newComment.value = newCommentDrafts.get(yaml.id) ?? "";
        showCommentsError("");
        commentsList.replaceChildren(el("p", { class: "review-hint", text: "Loading…" }));
        commentsDialog.showModal();
        newComment.focus();
        await refreshComments();
    }

    newComment.addEventListener("input", () => {
        if (commentsYaml) {
            newCommentDrafts.set(commentsYaml.id, newComment.value);
        }
    });

    commentsDialog.addEventListener("close", () => {
        // The button that opened the dialog may have been replaced while it was open
        if (commentsYaml) {
            focusControl(commentsYaml.id, "comments");
        }
    });

    async function refreshComments() {
        const yaml = commentsYaml;
        const thisLoad = ++latestCommentsLoad;
        let comments, error;
        try {
            comments = await request("GET", `${api}/yamls/${yaml.id}/comments`);
        } catch (e) {
            error = e;
        }
        // Another YAML's comments, or a newer list, may have been asked for in the meantime
        if (yaml !== commentsYaml || thisLoad !== latestCommentsLoad) {
            return;
        }
        if (error) {
            commentsList.replaceChildren();
            showCommentsError("Couldn't load the comments: " + error.message);
            return;
        }

        // Drafts of comments that are gone aren't kept
        for (const id of [...commentDrafts.keys()]) {
            if (!comments.some((c) => c.id === id)) {
                commentDrafts.delete(id);
            }
        }
        commentsList.replaceChildren(...(comments.length
            ? comments.map(commentElement)
            : [el("p", { class: "review-hint", text: "No comments yet." })]));
    }

    function commentElement(comment) {
        if (commentDrafts.has(comment.id)) {
            return commentEditor(comment);
        }

        const body = el("div", { class: "review-comment-body", text: comment.content });
        const meta = el("div", { class: "review-comment-meta" },
            el("strong", { text: comment.author_name }),
            el("span", { text: formatTime(comment.created_at) }),
            comment.edited_at && el("span", { text: "(edited)", title: formatTime(comment.edited_at) }));
        const box = el("div", { class: "review-comment" }, meta, body);

        const actions = el("div", { class: "review-comment-actions" });
        if (comment.can_edit) {
            actions.append(el("button", {
                type: "button", text: "Edit",
                onclick: () => {
                    commentDrafts.set(comment.id, comment.content);
                    const editor = commentEditor(comment);
                    box.replaceWith(editor);
                    editor.querySelector("textarea").focus();
                },
            }));
        }
        if (comment.can_delete) {
            actions.append(el("button", {
                type: "button", class: "cancel-button", text: "Delete",
                onclick: () => {
                    if (confirm("Delete this comment?")) {
                        commentChange(() => request("DELETE", `${api}/comments/${comment.id}`));
                    }
                },
            }));
        }
        if (actions.childElementCount) {
            meta.append(actions);
        }
        return box;
    }

    // A comment being edited. What's typed is kept in `commentDrafts` until it's saved or the
    // edit is cancelled, so that the list can be shown again meanwhile.
    function commentEditor(comment) {
        const textarea = el("textarea", { rows: 3, maxlength: 5000, "aria-label": "Comment" });
        textarea.value = commentDrafts.get(comment.id);
        textarea.addEventListener("input", () => commentDrafts.set(comment.id, textarea.value));

        const box = el("div", { class: "review-comment" });
        const save = el("button", {
            type: "button", text: "Save",
            onclick: async () => {
                if (save.disabled) {
                    return;
                }
                save.disabled = true;
                const content = textarea.value;
                await commentChange(async () => {
                    await request("PUT", `${api}/comments/${comment.id}`, { content });
                    commentDrafts.delete(comment.id);
                });
                save.disabled = false;
            },
        });
        const cancel = el("button", {
            type: "button", text: "Cancel",
            onclick: () => {
                commentDrafts.delete(comment.id);
                box.replaceWith(commentElement(comment));
            },
        });
        box.append(textarea, el("div", { class: "review-comment-actions" }, save, cancel));
        return box;
    }

    // Changes the comments, then shows them and the counts in the table as they are after it
    async function commentChange(action) {
        const yaml = commentsYaml;
        showCommentsError("");
        try {
            await action();
        } catch (e) {
            // Shown where it happened: in the dialog if it's still about that YAML
            if (commentsDialog.open && commentsYaml === yaml) {
                showCommentsError(e.message);
            } else {
                notify(`Couldn't change the comments of ${yaml.slot_name}: ${e.message}`);
            }
            return false;
        }
        if (commentsYaml === yaml) {
            await refreshComments();
        }
        // The counts in the table: comments don't change what the filters flag
        change(() => {}, loadStatus);
        return true;
    }

    addCommentButton.addEventListener("click", async () => {
        if (addCommentButton.disabled) {
            return;
        }
        addCommentButton.disabled = true;
        const yaml = commentsYaml;
        const content = newComment.value;
        const added = await commentChange(() =>
            request("POST", `${api}/yamls/${yaml.id}/comments`, { content }));
        addCommentButton.disabled = false;
        if (added) {
            newCommentDrafts.delete(yaml.id);
            // Unless the dialog moved on to another YAML, or more was typed meanwhile
            if (commentsYaml === yaml && newComment.value === content) {
                newComment.value = "";
            }
        }
    });
    document.getElementById("review-comments-close").addEventListener("click", () => commentsDialog.close());

    // == Import ==

    const importFile = document.getElementById("review-import-file");
    document.getElementById("review-import").addEventListener("click", () => importFile.click());
    importFile.addEventListener("change", async () => {
        const file = importFile.files[0];
        importFile.value = "";
        if (!file) {
            return;
        }
        const text = await file.text();
        await change(async () => {
            const added = await request("POST", `${api}/import`, text);
            notify(`Imported ${added.length} filter${added.length === 1 ? "" : "s"}`, "confirm");
        });
    });

    // == Editor ==

    const editor = document.getElementById("review-editor");
    const editorError = document.getElementById("review-editor-error");
    const fields = {
        name: document.getElementById("rf-name"),
        description: document.getElementById("rf-description"),
        game: document.getElementById("rf-game"),
        severity: document.getElementById("rf-severity"),
        whenEnabled: document.getElementById("rf-when-enabled"),
        json: document.getElementById("rf-json"),
    };
    // The filter being edited, and the ID of the room's filter it is, if it's one already
    let model = null;
    let editingId = null;
    let tab = "builder";
    // The "only for YAMLs where" condition while its box is unticked, to have it back when
    // the box is ticked again. It isn't saved.
    let setAsideWhen = null;

    function newCheck() {
        return { type: "check", path: "", check: { type: "truthy" } };
    }

    function openEditor(entry) {
        editingId = entry ? entry.id : null;
        const source = entry ? entry.filter : {
            name: "", description: "", game: null, when: null, then: newCheck(), severity: "warning",
        };
        model = structuredClone(source);
        setAsideWhen = null;
        model.then ??= newCheck();
        model.when ??= null;

        document.getElementById("review-editor-title").textContent = entry ? "Edit filter" : "New filter";
        // The lobby's games, and the room's that it doesn't have
        const games = [...new Set([...indexGames, ...state.yamls.flatMap((y) => y.games)])]
            .sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()));
        document.getElementById("rf-games").replaceChildren(...games.map((g) => el("option", { value: g })));

        hideEditorError();
        tab = "builder";
        try {
            if (entry?.error) {
                throw new Error(entry.error);
            }
            loadFieldsFromModel();
        } catch (e) {
            // A filter the builder doesn't know the shape of can still be fixed as JSON
            tab = "json";
            fields.json.value = JSON.stringify(source, null, 2);
            showEditorError("The builder can't show this filter, fix it here: " + e.message);
        }
        showTab();
        editor.showModal();
        (tab === "builder" ? fields.name : fields.json).focus();
    }

    // == Option suggestions ==

    // What the option fields suggest: the options of the filter's game, or, for a filter for
    // every game, the options of any of the room's games, those most of them have first. A
    // game's options are asked for once, unless they couldn't be read yet.
    const gameOptions = new Map();
    let suggestionsFor = 0;
    let suggestionRetry = null;
    // How long to wait for options that couldn't be read yet, and how many times
    const SUGGESTION_RETRY_MS = 5000;
    const SUGGESTION_RETRIES = 24;
    // How many games one request asks for, as the server takes
    const OPTION_GAMES_PER_REQUEST = 500;
    // Game names come from the YAMLs; one longer than this is no game, and could make the
    // request too big for the server
    const MAX_GAME_NAME_LENGTH = 200;

    // Asks for the options of the games not known yet, returns whether some can't be read yet
    async function fetchGameOptions(games) {
        const unknown = games.filter((g) => !gameOptions.has(g));
        let pending = false;
        for (let i = 0; i < unknown.length; i += OPTION_GAMES_PER_REQUEST) {
            const asked = unknown.slice(i, i + OPTION_GAMES_PER_REQUEST);
            let found;
            try {
                found = await request("POST", `${api}/options`, { games: asked });
            } catch {
                return true;
            }
            for (const game of asked) {
                if (found?.[game] && !found[game].pending) {
                    gameOptions.set(game, found[game].options);
                } else {
                    pending = true;
                }
            }
        }
        return pending;
    }

    async function suggestOptions(retries = SUGGESTION_RETRIES) {
        const thisRequest = ++suggestionsFor;
        clearTimeout(suggestionRetry);
        const list = document.getElementById("rf-options");
        const game = fields.game.value.trim();
        const games = (game ? [game] : [...new Set(state.yamls.flatMap((y) => y.games))])
            .filter((g) => g.length <= MAX_GAME_NAME_LENGTH);

        // Another game's options don't stay up while this one's come, but a retry for the same
        // games leaves what's known in place
        if (retries === SUGGESTION_RETRIES && games.some((g) => !gameOptions.has(g))) {
            list.replaceChildren();
        }
        const pending = await fetchGameOptions(games);
        if (thisRequest !== suggestionsFor || !editor.open) {
            return;
        }

        // Each option once, with how many of the games have it
        const known = games.filter((g) => gameOptions.get(g)?.length);
        const counts = new Map();
        for (const g of known) {
            for (const option of gameOptions.get(g)) {
                const seen = counts.get(option.name);
                counts.set(option.name, { option: seen?.option ?? option, count: (seen?.count ?? 0) + 1 });
            }
        }
        const options = [...counts.values()]
            .sort((a, b) => b.count - a.count || a.option.name.localeCompare(b.option.name));
        const shown = options.map(({ option, count }) => {
            const named = option.display_name !== option.name ? option.display_name : "";
            const shared = known.length > 1 ? `${count}/${known.length}` : "";
            const extra = [named, shared].filter(Boolean).join(", ");
            // Some browsers show only the label, so it names the option too
            return { value: option.name, label: extra ? `${option.name} (${extra})` : "" };
        });
        // Rebuilding the list closes it in some browsers, a retry that changes nothing doesn't
        const same = list.options.length === shown.length
            && shown.every((o, i) => list.options[i].value === o.value
                && (list.options[i].getAttribute("label") ?? "") === o.label);
        if (!same) {
            list.replaceChildren(...shown.map((o) => el("option", { value: o.value, label: o.label || undefined })));
        }

        if (pending && retries > 0) {
            suggestionRetry = setTimeout(() => suggestOptions(retries - 1), SUGGESTION_RETRY_MS);
        }
    }

    // After a pause in typing, not for every partial name
    let gameTyping = null;
    fields.game.addEventListener("input", () => {
        // A retry would ask for the name being typed
        clearTimeout(suggestionRetry);
        clearTimeout(gameTyping);
        gameTyping = setTimeout(() => suggestOptions(), 400);
    });
    editor.addEventListener("close", () => {
        // What's still coming doesn't fill the next filter's suggestions
        suggestionsFor++;
        clearTimeout(suggestionRetry);
        clearTimeout(gameTyping);
    });

    function loadFieldsFromModel() {
        fields.name.value = model.name ?? "";
        fields.description.value = model.description ?? "";
        fields.game.value = model.game ?? "";
        suggestOptions();
        fields.severity.value = model.severity ?? "warning";
        fields.whenEnabled.checked = model.when !== null;
        renderPredicates();
    }

    function readFieldsIntoModel() {
        model.name = fields.name.value.trim();
        const description = fields.description.value.trim();
        model.description = description || undefined;
        model.game = fields.game.value.trim() || null;
        model.severity = fields.severity.value;
    }

    fields.whenEnabled.addEventListener("change", () => {
        if (fields.whenEnabled.checked) {
            model.when = setAsideWhen ?? newCheck();
            setAsideWhen = null;
        } else {
            setAsideWhen = model.when;
            model.when = null;
        }
        renderPredicates();
    });

    function renderPredicates() {
        document.getElementById("rf-then").replaceChildren(
            predicateEditor(model.then, (p) => { model.then = p; }, null));
        const when = document.getElementById("rf-when");
        when.replaceChildren(model.when === null ? "" :
            predicateEditor(model.when, (p) => { model.when = p; }, null));
    }

    // The editor of a condition. `set` replaces it in its parent, `remove` takes it out of the
    // group it is in, when it is in one.
    function predicateEditor(pred, set, remove) {
        const typeSelect = el("select", { class: "rf-pred-type" },
            GROUPS.map((g) => el("option", { value: g.type, text: g.label, selected: g.type === pred.type })));
        typeSelect.addEventListener("change", () => {
            set(convertPredicate(pred, typeSelect.value));
            renderPredicates();
        });

        const header = el("div", { class: "rf-pred-header" }, typeSelect);
        const box = el("div", { class: `rf-pred rf-pred-${pred.type}` }, header);

        if (pred.type === "check") {
            header.append(...checkFields(pred));
        } else if (pred.type === "locations") {
            // The count is a number, compared like the number of entries of an option
            header.append(...numericCheckFields(pred));
        } else if (pred.type === "expression") {
            const expression = el("input", {
                type: "text", value: pred.expression ?? "", class: "rf-expression",
                placeholder: "(MinPonCost + MaxPonCost) / 2 > 300",
                title: "Options, numbers, + - * /, parentheses, min(..) and max(..), and one comparison: "
                    + "> >= < <= == !=. An option the YAML doesn't set has its default; one that can roll "
                    + "several values matches if one of them could.",
            });
            expression.addEventListener("input", () => { pred.expression = expression.value.trim(); });
            header.append(expression);
        } else if (pred.type === "not") {
            box.append(el("div", { class: "rf-pred-children" },
                predicateEditor(pred.predicate, (p) => { pred.predicate = p; }, null)));
        } else {
            if (pred.type === "at_least") {
                const clampCount = (value) => Math.min(Math.max(toInteger(value), 1), pred.predicates.length);
                pred.count = clampCount(pred.count);
                header.append(
                    numberInput(pred.count, clampCount, (n) => { pred.count = n; }, { min: 1, max: pred.predicates.length }),
                    el("span", { text: "of" }));
            }
            const children = el("div", { class: "rf-pred-children" });
            // A group keeps at least one condition: an empty "all of" would match every YAML
            const removable = pred.predicates.length > 1;
            pred.predicates.forEach((child, i) => {
                children.append(predicateEditor(child,
                    (p) => { pred.predicates[i] = p; },
                    removable ? () => {
                        pred.predicates.splice(i, 1);
                        if (pred.type === "at_least") {
                            pred.count = Math.min(pred.count, pred.predicates.length);
                        }
                        renderPredicates();
                    } : null));
            });
            children.append(el("div", { class: "rf-pred-add" },
                el("button", {
                    type: "button", text: "Add an option",
                    onclick: () => { pred.predicates.push(newCheck()); renderPredicates(); },
                }),
                el("button", {
                    type: "button", text: "Add a group",
                    onclick: () => { pred.predicates.push({ type: "or", predicates: [newCheck()] }); renderPredicates(); },
                }),
            ));
            box.append(children);
        }

        if (remove) {
            header.append(el("button", {
                type: "button", class: "rf-remove", title: "Remove", onclick: remove,
            }, el("i", { class: "fa fa-xmark" })));
        }
        return box;
    }

    // Turns a condition into another type of condition, keeping what can be kept
    function convertPredicate(pred, type) {
        const children = pred.predicates ?? (pred.type === "not" ? [pred.predicate] : [pred]);
        switch (type) {
            case "check":
                return pred.type === "check" ? pred : (children.find((c) => c.type === "check") ?? newCheck());
            case "not":
                return { type: "not", predicate: pred.type === "not" ? pred.predicate : pred };
            case "expression":
                return pred.type === "expression"
                    ? pred
                    : (children.find((c) => c.type === "expression") ?? { type: "expression", expression: "" });
            case "locations":
                return pred.type === "locations"
                    ? pred
                    : (children.find((c) => c.type === "locations")
                        ?? { type: "locations", check: { type: "greater_than", value: 0 } });
            case "at_least":
                return { type: "at_least", count: 1, predicates: children };
            default:
                return { type, predicates: children };
        }
    }

    function checkFields(pred) {
        const path = el("input", {
            type: "text", value: pred.path, placeholder: "option", class: "rf-path", list: "rf-options",
        });
        path.addEventListener("input", () => { pred.path = path.value.trim(); });

        const typeSelect = el("select", {},
            CHECKS.map((c) => el("option", { value: c.type, text: c.label, selected: c.type === pred.check.type })));
        const values = el("span", { class: "rf-values" });
        const renderValues = () => values.replaceChildren(...valueFields(pred.check));
        typeSelect.addEventListener("change", () => {
            pred.check = convertCheck(pred.check, typeSelect.value);
            renderValues();
        });
        renderValues();

        return [path, typeSelect, values];
    }

    function convertCheck(check, type) {
        const spec = CHECKS.find((c) => c.type === type);
        const old = CHECKS.find((c) => c.type === check.type);
        if (spec.value === "text" && old.value === "text") {
            return { type, value: check.value };
        }
        if (spec.value === "number" && old.value === "number") {
            return { type, value: check.value };
        }
        switch (spec.value) {
            case "text": return { type, value: "" };
            case "number": return { type, value: 0 };
            case "range": return { type, min: 0, max: 0 };
            case "pattern": return { type, pattern: "" };
            case "count": return { type, check: { type: "greater_than", value: 0 } };
            default: return { type };
        }
    }

    // The inputs of what a check compares with
    function valueFields(check) {
        normalizeCheck(check);
        const spec = CHECKS.find((c) => c.type === check.type);
        const textInput = (value, onvalue) => {
            const elmt = el("input", { type: "text", value, class: "rf-value" });
            elmt.addEventListener("input", () => onvalue(elmt.value));
            return elmt;
        };

        switch (spec.value) {
            case "text":
                return [textInput(check.value, (v) => { check.value = v; })];
            case "number":
                return [numberInput(check.value, toInteger, (n) => { check.value = n; })];
            case "range":
                return [
                    numberInput(check.min, toInteger, (n) => { check.min = n; }),
                    el("span", { text: "and" }),
                    numberInput(check.max, toInteger, (n) => { check.max = n; }),
                ];
            case "pattern":
                return [textInput(check.pattern, (v) => { check.pattern = v; })];
            case "count":
                return numericCheckFields(check);
            default:
                return [];
        }
    }

    // The inputs of a numeric comparison: the `check` of `holder`, which is a count check or
    // a location count condition. One that isn't numeric, from JSON, starts over.
    function numericCheckFields(holder) {
        if (typeof holder.check !== "object" || holder.check === null || !COUNT_CHECKS.includes(holder.check.type)) {
            holder.check = { type: "greater_than", value: 0 };
        }
        const select = el("select", {},
            COUNT_CHECKS.map((t) => el("option", {
                value: t, text: CHECKS.find((c) => c.type === t).label, selected: t === holder.check.type,
            })));
        const values = el("span", { class: "rf-values" });
        const renderValues = () => values.replaceChildren(...countValueFields(holder.check));
        select.addEventListener("change", () => {
            holder.check = convertCheck(holder.check, select.value);
            renderValues();
        });
        renderValues();
        return [select, values];
    }

    // The number of entries is compared with numbers, but `equals` keeps its value as text
    function countValueFields(check) {
        if (check.type === "equals" || check.type === "not_equals") {
            check.value = String(toInteger(check.value));
            return [numberInput(check.value, toInteger, (n) => { check.value = String(n); }, { min: 0 })];
        }
        return valueFields(check);
    }

    // The server keeps numbers as 64-bit integers, and JavaScript can only be exact up to
    // 2^53, so they're kept within that
    function toInteger(value) {
        const n = Math.trunc(Number(value));
        if (!Number.isFinite(n)) {
            return 0;
        }
        return Math.min(Math.max(n, Number.MIN_SAFE_INTEGER), Number.MAX_SAFE_INTEGER);
    }

    // A number input that keeps the model a valid integer as it's typed in, and shows what
    // was kept once it's left (1.5 becomes 1)
    function numberInput(value, normalize, onvalue, attrs = {}) {
        const elmt = el("input", { type: "number", step: 1, value: String(value), class: "rf-small", ...attrs });
        elmt.addEventListener("input", () => onvalue(normalize(elmt.value)));
        elmt.addEventListener("change", () => { elmt.value = String(normalize(elmt.value)); });
        return elmt;
    }

    // Makes the values of a check the types the server takes, for checks written as JSON: text
    // for equals and contains, integers for comparisons. `numericCheckFields` sees to count's.
    function normalizeCheck(check) {
        const spec = CHECKS.find((c) => c.type === check.type);
        switch (spec.value) {
            case "text":
                check.value = check.value === undefined || check.value === null ? "" : String(check.value);
                break;
            case "number":
                check.value = toInteger(check.value);
                break;
            case "range":
                check.min = toInteger(check.min);
                check.max = toInteger(check.max);
                break;
            case "pattern":
                check.pattern = check.pattern === undefined || check.pattern === null ? "" : String(check.pattern);
                break;
        }
    }

    // The filter as the API takes it
    function filterFromModel() {
        readFieldsIntoModel();
        const filter = {
            name: model.name,
            game: model.game,
            when: model.when,
            then: model.then,
            severity: model.severity,
        };
        if (model.description) {
            filter.description = model.description;
        }
        return filter;
    }

    // Switches between the builder and the JSON, carrying the filter over
    function setTab(next) {
        if (next === "json" && tab === "builder") {
            fields.json.value = JSON.stringify(filterFromModel(), null, 2);
        }
        if (next === "builder" && tab === "json") {
            let parsed;
            try {
                parsed = JSON.parse(fields.json.value);
            } catch (e) {
                showEditorError("The JSON can't be read: " + e.message);
                return;
            }
            const isObject = (v) => typeof v === "object" && v !== null && !Array.isArray(v);
            if (!isObject(parsed) || !isObject(parsed.then)) {
                showEditorError("The JSON should be one filter, with a \"then\" condition");
                return;
            }
            const previous = model;
            model = parsed;
            model.when ??= null;
            setAsideWhen = null;
            try {
                loadFieldsFromModel();
            } catch (e) {
                // The JSON stays what's edited, and saved
                model = previous;
                showEditorError("The builder can't show this filter, keep editing its JSON: " + e.message);
                return;
            }
        }
        hideEditorError();
        tab = next;
        showTab();
    }

    function showTab() {
        document.getElementById("review-editor-builder").hidden = tab !== "builder";
        document.getElementById("review-editor-json").hidden = tab !== "json";
        for (const button of editor.querySelectorAll(".review-editor-tabs button")) {
            button.classList.toggle("selected", button.dataset.tab === tab);
        }
    }

    for (const button of editor.querySelectorAll(".review-editor-tabs button")) {
        button.addEventListener("click", () => setTab(button.dataset.tab));
    }

    function showEditorError(message) {
        editorError.textContent = message;
        editorError.hidden = false;
    }

    function hideEditorError() {
        editorError.hidden = true;
    }

    document.getElementById("rf-cancel").addEventListener("click", () => editor.close());
    const saveButton = document.getElementById("rf-save");
    saveButton.addEventListener("click", async () => {
        // A second click while the first is on its way would make the filter twice
        if (saveButton.disabled) {
            return;
        }
        saveButton.disabled = true;
        try {
            const body = tab === "json" ? fields.json.value : JSON.stringify(filterFromModel());
            if (editingId === null) {
                await request("POST", `${api}/filters`, body);
            } else {
                await request("PUT", `${api}/filters/${editingId}`, body);
            }
        } catch (e) {
            showEditorError(e.message);
            return;
        } finally {
            saveButton.disabled = false;
        }
        editor.close();
        // Queued with the other changes, so that it can't overtake a reload of theirs, or be
        // overtaken by one
        await change(() => {});
    });

    document.getElementById("review-new-filter").addEventListener("click", () => openEditor(null));

    load();
})();
