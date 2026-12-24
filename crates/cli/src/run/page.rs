//! Commands that read or drive the page of one window.

use super::Session;
use crate::args::{LocatorArgs, PageCommand, SnapshotArgs, WaitArgs};
use crate::commands::{self, SnapshotOptions};

pub async fn run(session: &Session, command: PageCommand) -> Result<(), String> {
    let client = &session.client;
    match command {
        PageCommand::Snapshot(args) => take_snapshot(session, args).await,
        PageCommand::Click { target } => commands::click(client, &session.refs(), &target).await,
        PageCommand::Dblclick { target } => {
            commands::dblclick(client, &session.refs(), &target).await
        }
        PageCommand::Hover { target } => commands::hover(client, &session.refs(), &target).await,
        PageCommand::Drag {
            source,
            target,
            steps,
            duration,
            strategy,
        } => {
            let refs = session.refs();
            commands::drag(client, &refs, &source, &target, steps, duration, &strategy).await
        }
        PageCommand::Focus { target } => commands::focus(client, &session.refs(), &target).await,
        PageCommand::Fill { target, text } => {
            commands::fill(client, &session.refs(), &target, &text.join(" ")).await
        }
        PageCommand::Type { target, text } => {
            commands::type_text(client, &session.refs(), &target, &text.join(" ")).await
        }
        PageCommand::Check { target } => commands::check(client, &session.refs(), &target).await,
        PageCommand::Uncheck { target } => {
            commands::uncheck(client, &session.refs(), &target).await
        }
        PageCommand::Select { target, values } => {
            commands::select(client, &session.refs(), &target, &values).await
        }
        PageCommand::Scroll {
            direction,
            amount,
            selector,
        } => {
            let refs = session.refs();
            commands::scroll(client, &refs, &direction, amount, selector.as_deref()).await
        }
        PageCommand::Scrollintoview { target } => {
            commands::scroll_into_view(client, &session.refs(), &target).await
        }
        PageCommand::Press { key } => commands::press(client, &key).await,
        PageCommand::Get {
            prop,
            target,
            extra,
        } => {
            let refs = session.refs();
            commands::get_prop(client, &refs, &prop, target.as_deref(), extra.as_deref()).await
        }
        PageCommand::Wait(args) => wait(session, args).await,
        PageCommand::Locator(args) => locator(session, args).await,
        PageCommand::Eval {
            script,
            timeout,
            bring_to_front,
        } => {
            if bring_to_front {
                commands::focus_window(client).await?;
            }
            commands::eval_js(client, &script.join(" "), timeout).await
        }
        PageCommand::Screenshot(args) => {
            commands::screenshot(client, &session.resolved, args).await
        }
        PageCommand::Dom { max_chars, html } => {
            let save = |refs| session.save_refs(refs);
            commands::show_dom(client, &session.window_id, max_chars, html, save).await
        }
        PageCommand::Find {
            selector,
            strategy,
            limit,
        } => {
            let save = |refs| session.save_refs(refs);
            commands::show_matches(client, &selector, &strategy, limit, save).await
        }
        PageCommand::Pointed => commands::pointed(client).await,
    }
}

async fn take_snapshot(session: &Session, args: SnapshotArgs) -> Result<(), String> {
    let options = SnapshotOptions {
        interactive: args.interactive,
        compact: args.compact,
        max_depth: args.depth,
        max_elements: args.max_elements,
        selector: args.selector,
        mode: args.mode,
        react_enrich: !args.no_react,
        follow_portals: !args.no_portals,
        max_tokens: args.max_tokens,
        no_split: args.no_split,
        time_budget_ms: args.time_budget_ms,
    };
    commands::show_snapshot(&session.client, options, |refs| session.save_refs(refs)).await
}

async fn wait(session: &Session, args: WaitArgs) -> Result<(), String> {
    if args.bring_to_front {
        commands::focus_window(&session.client).await?;
    }
    commands::wait_for(
        &session.client,
        &session.refs(),
        args.selector.as_deref(),
        args.text.as_deref(),
        args.url.as_deref(),
        args.load_state.as_deref(),
        args.function.as_deref(),
        args.state.as_deref(),
        args.timeout,
    )
    .await
}

async fn locator(session: &Session, args: LocatorArgs) -> Result<(), String> {
    commands::locator(
        &session.client,
        args.role.as_deref(),
        args.text.as_deref(),
        args.label.as_deref(),
        args.placeholder.as_deref(),
        args.alt.as_deref(),
        args.title.as_deref(),
        args.test_id.as_deref(),
        args.name.as_deref(),
        args.exact,
        args.first,
        args.last,
        args.nth,
        args.action.as_deref(),
        args.value.as_deref(),
    )
    .await
}
