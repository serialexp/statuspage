use crate::config::{BrandingAssets, Config, DEFAULT_DEPLOY_MAX_DURATION_SECS};
use crate::model::{
    BannerStatus, DayBar, Health, HistorySnapshot, IncidentBanner, SnapshotDataState,
    StatusSnapshot, TimelineDeploy, TimelineLevel, TimelineSnapshot, bar_level,
};
use crate::snapshot::{DAY_SECS, civil_from_days};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryHorizon {
    Days90,
    Year1,
}

const INCIDENT_BANNER_CSS: &str = r#"
        .incident-banner {
            border: 1px solid #e2e8f0; border-left-width: 4px; border-radius: 8px;
            padding: 1rem 1.25rem; margin-bottom: 2rem; background: #fff;
        }
        .incident-banner.active { border-left-color: #f59e0b; background: #fffbeb; }
        .incident-banner.resolved { border-left-color: #16a34a; background: #f0fdf4; }
        .incident-head { display: flex; align-items: center; gap: 0.6rem; margin-bottom: 0.6rem; }
        .incident-badge {
            display: inline-block; padding: 0.125rem 0.5rem; border-radius: 4px;
            font-size: 0.75rem; font-weight: 600; letter-spacing: 0.025em;
        }
        .incident-badge.active { background: #fef3c7; color: #92400e; }
        .incident-badge.resolved { background: #dcfce7; color: #166534; }
        .incident-title { font-weight: 600; color: #0f172a; }
        .incident-updates { list-style: none; margin: 0; padding: 0; }
        .incident-updates li {
            font-size: 0.8125rem; color: #475569; padding: 0.2rem 0;
            display: flex; gap: 0.5rem; flex-wrap: wrap;
        }
        .incident-updates .u-time { font-family: monospace; color: #94a3b8; white-space: nowrap; }
        .incident-updates .u-status { font-weight: 600; color: #334155; }
"#;

pub fn render_html(config: &Config, assets: &BrandingAssets, snapshot: &StatusSnapshot) -> String {
    let rows = &snapshot.rows;
    let deploys_by_day = &snapshot.deploys_by_day;
    let banner = snapshot.banner.as_ref();

    let mut body = String::new();
    body.push_str(
        r#"<table>
        <colgroup>
            <col class="col-service"><col class="col-history"><col class="col-status"><col class="col-uptime">
        </colgroup>
        <thead><tr>
            <th>Service</th><th>Last 30 days</th><th>Status</th><th class="uptime">Uptime (30d)</th>
        </tr></thead>
        <tbody>"#,
    );

    if let Some(deploys_cfg) = &config.deploys
        && !deploys_by_day.is_empty()
    {
        body.push_str(&format!(
            r#"<tr class="deploy-row">
                <td class="job">{label}</td>
                <td class="history">{strip}</td>
                <td></td><td></td>
            </tr>"#,
            label = html_escape(&deploys_cfg.label),
            strip = render_deploy_strip(deploys_by_day),
        ));
    }

    for group in rows {
        let icon_prefix = if group.icon.is_empty() {
            String::new()
        } else {
            format!("{} ", html_escape(&group.icon))
        };
        body.push_str(&format!(
            r#"<tr class="group-header"><td colspan="4">{icon_prefix}{name}</td></tr>"#,
            name = html_escape(&group.name),
        ));

        for svc in &group.services {
            let (status_label, status_class) = svc.health.render();
            let uptime_str = format_uptime_opt(svc.uptime_30d);

            body.push_str(&format!(
                r#"<tr class="{status_class}">
                    <td class="job">{name}<span class="mobile-status {status_class}">{status_label}</span></td>
                    <td class="history">{history}</td>
                    <td class="status"><span class="badge {status_class}">{status_label}</span></td>
                    <td class="uptime">{uptime_str}</td>
                </tr>"#,
                name = html_escape(&svc.name),
                history = render_bars(&svc.bars, Some(&svc.slug)),
                status_class = status_class,
                status_label = status_label,
                uptime_str = uptime_str,
            ));
        }
    }

    body.push_str("</tbody></table>");

    let now = format!(
        "{} {} UTC",
        format_day(snapshot.generated_at),
        format_hms(snapshot.generated_at)
    );
    let banner_open = banner
        .and_then(|b| b.current())
        .is_some_and(|u| u.status != BannerStatus::Resolved);
    let banner_html = banner.map(render_banner).unwrap_or_default();
    let uncertainty_html = match &snapshot.data_state {
        SnapshotDataState::Live => String::new(),
        SnapshotDataState::HistoricalOnly {
            last_vm_success_at,
            history_through,
            error,
        } => format!(
            r#"<section class="data-warning"><strong>Current status is uncertain.</strong> Metrics backend could not be queried. Showing completed historical days through {history_through}; the last successful metrics snapshot was {last_success}.<span class="data-warning-detail">{error}</span></section>"#,
            history_through = format_day(*history_through),
            last_success = html_escape(&format!(
                "{} {} UTC",
                format_day(*last_vm_success_at),
                format_hms(*last_vm_success_at)
            )),
            error = html_escape(error),
        ),
    };

    let all_ok = matches!(snapshot.data_state, SnapshotDataState::Live)
        && !banner_open
        && rows
            .iter()
            .flat_map(|g| g.services.iter())
            .all(|svc| matches!(svc.health, Health::Up | Health::MostlyUp));
    let favicon = assets.favicon_data_uri(all_ok);
    let favicon_mime = &assets.favicon_mime;
    let logo = &assets.logo_data_uri;
    let title = html_escape(&config.site.title);
    let powered_by = if config.site.powered_by_url.is_empty() {
        html_escape(&config.site.powered_by_name)
    } else {
        format!(
            r#"<a href="{url}">{name}</a>"#,
            url = html_escape(&config.site.powered_by_url),
            name = html_escape(&config.site.powered_by_name),
        )
    };
    let refresh_footer = if config.site.refresh_secs > 0 {
        format!(" · Refreshes every {}s", config.site.refresh_secs)
    } else {
        String::new()
    };
    let refresh_script = if config.site.refresh_secs > 0 {
        format!(
            "setTimeout(function () {{ location.reload(); }}, {});",
            config.site.refresh_secs.saturating_mul(1000)
        )
    } else {
        String::new()
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <link rel="icon" type="{favicon_mime}" href="{favicon}">
    <title>{title}</title>
    <style>
        *, *::before, *::after {{ box-sizing: border-box; margin: 0; padding: 0; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
            background: #f8fafc; color: #1e293b; padding: 2rem; max-width: 900px; margin: 0 auto;
        }}
        h1 {{
            font-size: 1.75rem; margin-bottom: 0.25rem; color: #0f172a;
            display: flex; align-items: center; gap: 0.6rem;
        }}
        h1 .logo {{ width: 2rem; height: 2rem; display: block; }}
        .subtitle {{ color: #64748b; margin-bottom: 2rem; font-size: 0.875rem; }}
        table {{ width: 100%; border-collapse: collapse; table-layout: fixed; }}
        col.col-service {{ width: 26%; }}
        col.col-history {{ width: 42%; }}
        col.col-status {{ width: 17%; }}
        col.col-uptime {{ width: 15%; }}
        th, td {{
            text-align: left; padding: 0.5rem 0.75rem; font-size: 0.875rem;
            overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
        }}
        thead th {{
            color: #64748b; font-weight: 600; font-size: 0.75rem;
            text-transform: uppercase; letter-spacing: 0.05em;
            border-bottom: 1px solid #e2e8f0;
        }}
        tbody td {{ border-top: 1px solid #e2e8f0; }}
        tr.group-header td {{
            color: #475569; font-weight: 600; font-size: 1rem;
            padding-top: 1.25rem; border-top: none;
        }}
        .job {{ font-weight: 500; }}
        .mobile-status {{ display: none; }}
        .badge {{
            display: inline-block; padding: 0.125rem 0.5rem; border-radius: 4px;
            font-size: 0.75rem; font-weight: 600; letter-spacing: 0.025em;
        }}
        .badge.up {{ background: #dcfce7; color: #166534; }}
        .badge.mostly-up {{ background: #ecfccb; color: #3f6212; }}
        .badge.degraded {{ background: #fef3c7; color: #92400e; }}
        .badge.down {{ background: #fee2e2; color: #991b1b; }}
        .badge.unknown {{ background: #e2e8f0; color: #334155; }}
        .uptime {{ font-family: monospace; text-align: right; color: #475569; }}
        tr.degraded td {{ background: #fffbeb; }}
        tr.down td {{ background: #fef2f2; }}
        tr.unknown td {{ background: #f8fafc; }}
        td.history {{ overflow: visible; }}
        .bars {{ display: flex; gap: 2px; align-items: stretch; height: 26px; }}
        .bar {{ flex: 1 1 0; min-width: 2px; border-radius: 1px; background: #e2e8f0; text-decoration: none; }}
        .bar.perfect {{ background: #16a34a; }}
        .bar.partial {{ background: #7ac943; }}
        .bar.degraded {{ background: #f59e0b; }}
        .bar.down {{ background: #ef4444; }}
        .bar.nodata {{ background: #e2e8f0; }}
        tr.deploy-row td {{ border-top: none; padding-top: 0.25rem; padding-bottom: 0.25rem; }}
        tr.deploy-row .job {{ color: #64748b; font-weight: 500; font-size: 0.8125rem; }}
        .deploys {{ display: flex; gap: 2px; align-items: center; height: 12px; }}
        .deploy-cell {{ flex: 1 1 0; min-width: 2px; display: flex; justify-content: center; align-items: center; }}
        .deploy-cell .deploy-tick {{
            width: 7px; height: 7px; border-radius: 50%;
            background: #2563eb; cursor: default;
        }}
        .footer {{ margin-top: 2rem; font-size: 0.75rem; color: #94a3b8; text-align: center; }}
        a {{ color: #2563eb; }}
        #tip {{
            position: fixed; z-index: 50; pointer-events: none;
            background: #0f172a; color: #f8fafc; padding: 0.375rem 0.5rem;
            border-radius: 6px; font-size: 0.75rem; line-height: 1.4;
            box-shadow: 0 4px 12px rgba(15,23,42,0.25);
            opacity: 0; transition: opacity 0.08s ease; max-width: 20rem;
            white-space: pre-wrap;
            font-variant-numeric: tabular-nums;
        }}
        #tip.show {{ opacity: 1; }}
        .bar:focus-visible {{ outline: 2px solid #2563eb; outline-offset: 2px; }}
        {INCIDENT_BANNER_CSS}
        .data-warning {{ border: 1px solid #f59e0b; border-left-width: 4px; border-radius: 8px; padding: 1rem 1.25rem; margin-bottom: 2rem; background: #fffbeb; color: #78350f; font-size: .875rem; line-height: 1.5; }}
        .data-warning-detail {{ display: block; margin-top: .35rem; color: #92400e; font-family: monospace; font-size: .75rem; }}
        @media (max-width: 600px) {{
            body {{ padding: 0.75rem; }}
            h1 {{ font-size: 1.5rem; }}
            .subtitle {{ margin-bottom: 1.25rem; }}
            col.col-service {{ width: 31%; }}
            col.col-history {{ width: 52%; }}
            col.col-status {{ display: none; }}
            col.col-uptime {{ width: 17%; }}
            th, td {{ padding: 0.5rem 0.25rem; }}
            th:nth-child(3), td.status {{ display: none; }}
            .mobile-status.mostly-up, .mobile-status.degraded, .mobile-status.down, .mobile-status.unknown {{
                display: block; margin-top: 0.125rem; font-size: 0.6875rem; font-weight: 600;
            }}
            .mobile-status.mostly-up {{ color: #3f6212; }}
            .mobile-status.degraded {{ color: #92400e; }}
            .mobile-status.down {{ color: #991b1b; }}
            .mobile-status.unknown {{ color: #475569; }}
            tr.group-header td {{ padding-top: 1rem; }}
            tr.deploy-row td {{ padding-top: 0.25rem; padding-bottom: 0.25rem; }}
            .incident-banner {{ padding: 0.75rem; margin-bottom: 1.25rem; }}
            .footer {{ margin-top: 1.25rem; }}
        }}
    </style>
</head>
<body>
    <h1><img class="logo" src="{logo}" alt="" width="32" height="32"> {title}</h1>
    <p class="subtitle">Last updated: {now} · 30-day uptime · All dates and times are UTC</p>
    {uncertainty_html}
    {banner_html}
    {body}
    <p class="footer">
        Powered by {powered_by}
        · <a href="/history/90d">90-day history</a>
        · <a href="/history/1y">One-year history</a>{refresh_footer}
    </p>
    <div id="tip" role="tooltip"></div>
    <script>
        (function () {{
            var tip = document.getElementById("tip");
            var nodes = document.querySelectorAll(".bar[title], .deploy-tick[title]");
            nodes.forEach(function (el) {{
                el.dataset.tip = el.getAttribute("title");
                el.removeAttribute("title");
                if (el.classList.contains("deploy-tick")) el.setAttribute("tabindex", "0");
                function show() {{
                    tip.textContent = el.dataset.tip;
                    tip.classList.add("show");
                    var r = el.getBoundingClientRect();
                    var tr = tip.getBoundingClientRect();
                    var left = r.left + r.width / 2 - tr.width / 2;
                    left = Math.max(8, Math.min(left, window.innerWidth - tr.width - 8));
                    var top = r.top - tr.height - 8;
                    if (top < 8) top = r.bottom + 8;
                    if (top + tr.height > window.innerHeight - 8) {{
                        top = Math.max(8, window.innerHeight - tr.height - 8);
                    }}
                    tip.style.left = left + "px";
                    tip.style.top = top + "px";
                }}
                function hide() {{ tip.classList.remove("show"); }}
                el.addEventListener("mouseenter", show);
                el.addEventListener("focus", show);
                el.addEventListener("mouseleave", hide);
                el.addEventListener("blur", hide);
            }});
        }})();
        {refresh_script}
    </script>
</body>
</html>"#
    )
}

pub fn render_history_html(
    config: &Config,
    assets: &BrandingAssets,
    snapshot: &HistorySnapshot,
    horizon: HistoryHorizon,
) -> String {
    let (heading, period, other_href, other_label, link_days) = match horizon {
        HistoryHorizon::Days90 => (
            "90-day history",
            "90-day",
            "/history/1y",
            "One-year history",
            true,
        ),
        HistoryHorizon::Year1 => (
            "One-year history",
            "52-week",
            "/history/90d",
            "90-day history",
            false,
        ),
    };

    let mut body = String::from(
        r#"<table><colgroup><col class="col-service"><col class="col-history"><col class="col-uptime"></colgroup><thead><tr><th>Service</th><th>Availability</th><th class="uptime">Uptime</th></tr></thead><tbody>"#,
    );
    let mut current_group: Option<&str> = None;
    for row in &snapshot.rows {
        if current_group != Some(row.group_name.as_str()) {
            current_group = Some(row.group_name.as_str());
            let icon_prefix = if row.group_icon.is_empty() {
                String::new()
            } else {
                format!("{} ", html_escape(&row.group_icon))
            };
            body.push_str(&format!(
                r#"<tr class="group-header"><td colspan="3">{icon_prefix}{name}</td></tr>"#,
                name = html_escape(&row.group_name),
            ));
        }
        let (uptime, bars) = match horizon {
            HistoryHorizon::Days90 => (row.uptime_90d, &row.bars_90d),
            HistoryHorizon::Year1 => (row.uptime_1y, &row.bars_1y),
        };
        let slug = link_days.then_some(row.service_slug.as_str());
        body.push_str(&format!(
            r#"<tr><td class="job">{name}</td><td class="history">{history}</td><td class="uptime">{uptime}</td></tr>"#,
            name = html_escape(&row.service_name),
            history = render_bars(bars, slug),
            uptime = format_uptime_opt(uptime),
        ));
    }
    body.push_str("</tbody></table>");

    let generated = format!(
        "{} {} UTC",
        format_day(snapshot.generated_at),
        format_hms(snapshot.generated_at)
    );
    let site_title = html_escape(&config.site.title);
    let logo = &assets.logo_data_uri;
    let favicon = assets.favicon_data_uri(true);
    let favicon_mime = &assets.favicon_mime;

    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><link rel="icon" type="{favicon_mime}" href="{favicon}"><title>{site_title} · {heading}</title><style>
        *,*::before,*::after{{box-sizing:border-box;margin:0;padding:0}}body{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:#f8fafc;color:#1e293b;padding:2rem;max-width:1100px;margin:0 auto}}h1{{font-size:1.75rem;margin-bottom:.25rem;color:#0f172a;display:flex;align-items:center;gap:.6rem}}h1 img{{width:2rem;height:2rem}}.subtitle{{color:#64748b;margin-bottom:2rem;font-size:.875rem}}table{{width:100%;border-collapse:collapse;table-layout:fixed}}.col-service{{width:22%}}.col-history{{width:66%}}.col-uptime{{width:12%}}th,td{{text-align:left;padding:.5rem .75rem;font-size:.875rem;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}thead th{{color:#64748b;font-weight:600;font-size:.75rem;text-transform:uppercase;letter-spacing:.05em;border-bottom:1px solid #e2e8f0}}tbody td{{border-top:1px solid #e2e8f0}}tr.group-header td{{color:#475569;font-weight:600;font-size:1rem;padding-top:1.25rem;border-top:none}}.job{{font-weight:500}}.uptime{{font-family:monospace;text-align:right;color:#475569}}td.history{{overflow:visible}}.bars{{display:flex;gap:1px;align-items:stretch;height:26px}}.bar{{flex:1 1 0;min-width:1px;border-radius:1px;background:#e2e8f0}}.bar.perfect{{background:#16a34a}}.bar.partial{{background:#7ac943}}.bar.degraded{{background:#f59e0b}}.bar.down{{background:#ef4444}}.bar.nodata{{background:#e2e8f0}}a{{color:#2563eb}}.footer{{margin-top:2rem;font-size:.75rem;color:#94a3b8;text-align:center}}@media(max-width:600px){{body{{padding:1rem}}.col-service{{width:32%}}.col-history{{width:68%}}.col-uptime{{display:none}}th.uptime,td.uptime{{display:none}}th,td{{padding:.45rem .3rem}}.bars{{gap:1px}}}}</style></head><body><h1><img src="{logo}" alt="">{site_title}</h1><p class="subtitle">{heading} · {period} weighted uptime · gray means no data · all dates and times are UTC · generated {generated}</p>{body}<p class="footer"><a href="/">Current status</a> · <a href="{other_href}">{other_label}</a></p></body></html>"#
    )
}

pub fn render_timeline_html(
    config: &Config,
    assets: &BrandingAssets,
    snapshot: &TimelineSnapshot,
) -> String {
    let day_start = snapshot.day_start;
    let day_end = day_start + DAY_SECS;
    let max_deploy_duration = config
        .deploys
        .as_ref()
        .map(|d| d.max_duration_secs)
        .unwrap_or(DEFAULT_DEPLOY_MAX_DURATION_SECS);
    let has_deploys_feature = config.deploys.is_some();

    let mut timeline = String::from(r#"<div class="timeline">"#);
    for seg in &snapshot.segments {
        let width_pct = (seg.end.saturating_sub(seg.start) as f64) * 100.0 / (DAY_SECS as f64);
        let title = format!(
            "{}–{} UTC · {} ({})",
            format_hms(seg.start),
            format_hms(seg.end),
            seg.level.label(),
            format_duration(seg.end.saturating_sub(seg.start)),
        );
        timeline.push_str(&format!(
            r#"<span class="segment {class}" style="width:{width:.4}%" title="{title}"></span>"#,
            class = seg.level.css_class(),
            width = width_pct,
            title = html_escape(&title),
        ));
    }

    for deploy in &snapshot.deploys {
        if let Some(end) = deploy.shaded_end_at(snapshot.generated_at, max_deploy_duration) {
            let clamped_start = deploy.started_at.clamp(day_start, day_end);
            let clamped_end = end.clamp(day_start, day_end);
            if clamped_end > clamped_start {
                let left_pct = (clamped_start - day_start) as f64 * 100.0 / (DAY_SECS as f64);
                let width_pct = (clamped_end - clamped_start) as f64 * 100.0 / (DAY_SECS as f64);
                timeline.push_str(&format!(
                    r#"<span class="deploy-window" style="left:{left:.4}%;width:{width:.4}%"></span>"#,
                    left = left_pct,
                    width = width_pct,
                ));
            }
        }
        if deploy.started_at >= day_start && deploy.started_at < day_end {
            let left_pct = (deploy.started_at - day_start) as f64 * 100.0 / (DAY_SECS as f64);
            let title = deploy_line_title(deploy, snapshot.generated_at, max_deploy_duration);
            timeline.push_str(&format!(
                r#"<span class="deploy-line" style="left:{left:.4}%" title="{title}"></span>"#,
                left = left_pct,
                title = html_escape(&title),
            ));
        }
    }
    timeline.push_str("</div>");

    enum EventItem<'a> {
        State(u64, &'a crate::model::TimelineSegment),
        Deploy(u64, &'a TimelineDeploy),
    }
    let mut items: Vec<EventItem<'_>> = snapshot
        .segments
        .iter()
        .map(|s| EventItem::State(s.start, s))
        .collect();
    for d in &snapshot.deploys {
        if d.started_at >= day_start && d.started_at < day_end {
            items.push(EventItem::Deploy(d.started_at, d));
        }
    }
    items.sort_by_key(|item| match item {
        EventItem::State(ts, _) => (*ts, 0u8),
        EventItem::Deploy(ts, _) => (*ts, 1u8),
    });

    let mut events = String::new();
    for item in items {
        match item {
            EventItem::State(_, seg) => {
                events.push_str(&format!(
                    r#"<li><i class="event-dot {class}"></i><time>{time}</time><span>{label}</span><span class="lasted">{dur}</span></li>"#,
                    class = seg.level.css_class(),
                    time = format_hms(seg.start),
                    label = seg.level.label(),
                    dur = format_duration(seg.end.saturating_sub(seg.start)),
                ));
            }
            EventItem::Deploy(_, deploy) => {
                let outcome = match deploy.result.as_deref() {
                    Some(res) => format!(" ({res})"),
                    None => String::new(),
                };
                let lasted = match deploy.finished_at {
                    Some(fin) => format_duration(fin.saturating_sub(deploy.started_at)),
                    None if deploy.is_pending_at(snapshot.generated_at, max_deploy_duration) => {
                        "running".to_string()
                    }
                    None => "no end recorded".to_string(),
                };
                events.push_str(&format!(
                    r#"<li class="deploy-event"><i class="event-dot deploy"></i><time>{time}</time><span>Deploy{sha}{outcome}</span><span class="lasted">{lasted}</span></li>"#,
                    time = format_hms(deploy.started_at),
                    sha = deploy_sha_suffix(deploy),
                    outcome = html_escape(&outcome),
                    lasted = html_escape(&lasted),
                ));
            }
        }
    }
    if events.is_empty() {
        events.push_str(r#"<li><span>No observations recorded for this day.</span></li>"#);
    }

    let all_ok = snapshot
        .segments
        .iter()
        .all(|s| matches!(s.level, TimelineLevel::Up | TimelineLevel::MostlyUp));
    let site_title = html_escape(&config.site.title);
    let service = html_escape(&snapshot.service_name);
    let day = format_day(day_start);
    let step = config.metrics.scrape_step_secs;
    let generated = format!(
        "{} {} UTC",
        format_day(snapshot.generated_at),
        format_hms(snapshot.generated_at)
    );
    let logo = &assets.logo_data_uri;
    let favicon = assets.favicon_data_uri(all_ok);
    let favicon_mime = &assets.favicon_mime;
    let deploy_legend = if has_deploys_feature {
        r#"<span><i class="swatch deploy"></i>Deploy</span>"#
    } else {
        ""
    };
    let deploy_note = if has_deploys_feature {
        " A dark line marks when a production deploy started; the hatched area after it lasts until the deploy finished."
    } else {
        ""
    };
    let events_heading = if has_deploys_feature {
        "State changes and deploys"
    } else {
        "State changes"
    };

    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><link rel="icon" type="{favicon_mime}" href="{favicon}"><title>{site_title} · {service} · {day}</title><style>
        *,*::before,*::after{{box-sizing:border-box;margin:0;padding:0}}body{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:#f8fafc;color:#1e293b;padding:2rem;max-width:900px;margin:0 auto}}h1{{font-size:1.75rem;color:#0f172a;display:flex;align-items:center;gap:.6rem}}h1 img{{width:2rem;height:2rem}}h2{{font-size:1.25rem;margin-top:2rem}}.subtitle,.note{{color:#64748b;font-size:.875rem;line-height:1.5}}.subtitle{{margin:.25rem 0 2rem}}.timeline{{position:relative;display:flex;width:100%;height:42px;border-radius:6px;overflow:hidden;background:#cbd5e1;box-shadow:inset 0 0 0 1px #cbd5e1}}.segment{{display:block;min-width:0;height:100%}}.deploy-window,.swatch.deploy{{background:repeating-linear-gradient(135deg,rgba(15,23,42,.32) 0 3px,transparent 3px 7px)}}.deploy-window{{position:absolute;top:0;bottom:0;min-width:2px;pointer-events:none}}.deploy-line{{position:absolute;top:0;bottom:0;width:9px;margin-left:-4px;cursor:help}}.deploy-line::before{{content:"";position:absolute;top:0;bottom:0;left:3px;width:3px;background:#0f172a;box-shadow:0 0 0 1px rgba(255,255,255,.8)}}.swatch.deploy{{box-shadow:inset 2px 0 0 #0f172a}}.event-dot.deploy{{background:#0f172a}}li.deploy-event{{color:#475569}}.segment.up,.event-dot.up,.swatch.up{{background:#16a34a}}.segment.mostly-up,.event-dot.mostly-up,.swatch.mostly-up{{background:#7ac943}}.segment.degraded,.event-dot.degraded,.swatch.degraded{{background:#f59e0b}}.segment.down,.event-dot.down,.swatch.down{{background:#ef4444}}.segment.unknown,.event-dot.unknown,.swatch.unknown{{background:#cbd5e1}}.axis{{display:flex;justify-content:space-between;font-family:monospace;color:#64748b;font-size:.75rem;margin-top:.4rem}}.legend{{display:flex;gap:1rem;flex-wrap:wrap;margin:1rem 0 2rem;color:#475569;font-size:.8125rem}}.legend span{{display:flex;align-items:center;gap:.35rem}}.swatch,.event-dot{{width:.65rem;height:.65rem;border-radius:2px;display:inline-block}}ul{{list-style:none;margin-top:.75rem;background:#fff;border:1px solid #e2e8f0;border-radius:8px}}li{{display:flex;align-items:center;gap:.65rem;padding:.65rem .85rem;border-top:1px solid #e2e8f0;font-size:.875rem}}li:first-child{{border-top:0}}time{{font-family:monospace;color:#475569;min-width:5.5rem}}.lasted{{margin-left:auto;font-family:monospace;color:#64748b;font-size:.8125rem;text-align:right}}a{{color:#2563eb}}.footer{{margin-top:2rem;font-size:.75rem;color:#94a3b8;text-align:center}}@media(max-width:600px){{body{{padding:1rem}}h1{{font-size:1.5rem}}}}</style></head><body><h1><img src="{logo}" alt="">{site_title}</h1><p class="subtitle"><strong>{service}</strong> · {day} UTC · recorded availability</p>{timeline}<div class="axis"><span>00:00</span><span>06:00</span><span>12:00</span><span>18:00</span><span>24:00</span></div><div class="legend"><span><i class="swatch up"></i>Operational</span><span><i class="swatch mostly-up"></i>Mostly operational</span><span><i class="swatch degraded"></i>Degraded</span><span><i class="swatch down"></i>Down</span><span><i class="swatch unknown"></i>No data</span>{deploy_legend}</div><p class="note">This timeline shows the recorded public availability signal at approximately {step}-second resolution. Missing observations are shown as no data, not downtime.{deploy_note} All dates and times are UTC.</p><h2>{events_heading}</h2><ul>{events}</ul><p class="footer"><a href="/">Current status</a> · <a href="/history/90d">90-day history</a> · generated {generated}</p></body></html>"#
    )
}

pub fn render_unavailable_html(
    config: &Config,
    assets: &BrandingAssets,
    error: &str,
    banner: Option<&IncidentBanner>,
) -> String {
    let title = html_escape(&config.site.title);
    let banner_html = banner.map(render_banner).unwrap_or_default();
    let favicon = assets.favicon_data_uri(false);
    let favicon_mime = &assets.favicon_mime;
    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><link rel="icon" type="{favicon_mime}" href="{favicon}"><title>{title}</title><style>body{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:#f8fafc;color:#1e293b;padding:2rem;max-width:720px;margin:0 auto}}h1{{font-size:1.5rem;margin-bottom:1rem;color:#0f172a}}pre{{background:#fff;border:1px solid #e2e8f0;padding:1rem;border-radius:6px;overflow-x:auto;font-size:.8rem;color:#991b1b}}{INCIDENT_BANNER_CSS}</style></head><body><h1>{title} — metrics unavailable</h1>{banner_html}<p>Could not query the metrics backend right now.</p><pre>{err}</pre></body></html>"#,
        err = html_escape(error),
    )
}

pub fn render_timeline_error_html(config: &Config, message: &str) -> String {
    let title = html_escape(&config.site.title);
    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title><style>body{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:#f8fafc;color:#1e293b;padding:2rem;max-width:720px;margin:0 auto}}a{{color:#2563eb}}</style></head><body><h1>{title}</h1><p>{msg}</p><p><a href="/">Back to status</a></p></body></html>"#,
        msg = html_escape(message),
    )
}

pub fn render_banner(b: &IncidentBanner) -> String {
    let (label, class) = b
        .current()
        .map(|u| (u.status.label(), u.status.css_class()))
        .unwrap_or(("Investigating", "active"));

    let mut updates = String::new();
    for u in b.updates.iter().rev() {
        let note = u
            .note
            .as_deref()
            .map(|n| format!(" — {}", html_escape(n)))
            .unwrap_or_default();
        updates.push_str(&format!(
            r#"<li><span class="u-time">{day} {hm} UTC</span><span class="u-status">{status}</span>{note}</li>"#,
            day = format_day(u.at),
            hm = format_hm(u.at),
            status = u.status.label(),
            note = note,
        ));
    }

    format!(
        r#"<section class="incident-banner {class}">
            <div class="incident-head">
                <span class="incident-badge {class}">{label}</span>
                <span class="incident-title">Service incident</span>
            </div>
            <ul class="incident-updates">{updates}</ul>
        </section>"#
    )
}

pub fn render_bars(bars: &[DayBar], service_slug: Option<&str>) -> String {
    if bars.is_empty() {
        return String::new();
    }
    let mut out = String::from(r#"<div class="bars">"#);
    for (ts, avail) in bars {
        let (class, title) = match avail {
            Some(a) => (
                bar_level(*a).css_class(),
                format!("{}: {} available", format_day(*ts), format_uptime(*a)),
            ),
            None => ("nodata", format!("{}: no data", format_day(*ts))),
        };
        if let Some(slug) = service_slug {
            out.push_str(&format!(
                r#"<a class="bar {class}" href="/components/{slug}/days/{day}" title="{title}" aria-label="{title}"></a>"#,
                slug = html_escape(slug),
                day = format_day(*ts),
                title = html_escape(&title),
            ));
        } else {
            out.push_str(&format!(
                r#"<span class="bar {class}" title="{title}"></span>"#,
                title = html_escape(&title),
            ));
        }
    }
    out.push_str("</div>");
    out
}

pub fn render_deploy_strip(deploys_by_day: &[Vec<u64>]) -> String {
    let mut out = String::from(r#"<div class="deploys">"#);
    for times in deploys_by_day {
        if times.is_empty() {
            out.push_str(r#"<span class="deploy-cell"></span>"#);
        } else {
            out.push_str(&format!(
                r#"<span class="deploy-cell"><span class="deploy-tick" title="{title}"></span></span>"#,
                title = html_escape(&deploy_tooltip(times)),
            ));
        }
    }
    out.push_str("</div>");
    out
}

pub fn deploy_tooltip(times: &[u64]) -> String {
    let day = times.first().copied().map(format_day).unwrap_or_default();
    let plural = if times.len() == 1 {
        "deploy"
    } else {
        "deploys"
    };
    let mut out = format!("{day} · {} {plural} (UTC)", times.len());
    for &t in times {
        out.push('\n');
        out.push_str(&format_hms(t));
    }
    out
}

pub fn deploy_sha_suffix(deploy: &TimelineDeploy) -> String {
    if deploy.sha.is_empty() {
        String::new()
    } else {
        format!(" · {}", deploy.sha)
    }
}

pub fn deploy_line_title(
    deploy: &TimelineDeploy,
    generated_at: u64,
    max_duration_secs: u64,
) -> String {
    let started = format!(
        "Deploy started {} UTC{}",
        format_hms(deploy.started_at),
        deploy_sha_suffix(deploy)
    );
    match deploy.finished_at {
        Some(finished_at) => format!(
            "{started}\nFinished {} UTC ({})",
            format_hms(finished_at),
            format_duration(finished_at.saturating_sub(deploy.started_at))
        ),
        None if deploy.is_pending_at(generated_at, max_duration_secs) => {
            format!("{started}\nStill running")
        }
        None => format!("{started}\nNo end was recorded"),
    }
}

pub fn format_duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

pub fn format_hm(ts: u64) -> String {
    let secs_of_day = ts % DAY_SECS;
    format!("{:02}:{:02}", secs_of_day / 3600, (secs_of_day % 3600) / 60)
}

pub fn format_hms(ts: u64) -> String {
    let secs_of_day = ts % DAY_SECS;
    format!(
        "{:02}:{:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

pub fn format_day(ts: u64) -> String {
    let (y, m, d) = civil_from_days((ts / DAY_SECS) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_uptime(pct: f64) -> String {
    if pct >= 99.99 {
        "100%".to_string()
    } else {
        format!("{pct:.2}%")
    }
}

pub fn format_uptime_opt(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format_uptime(p),
        None => "—".to_string(),
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
