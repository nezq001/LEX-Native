export const LexNativeStatus = async () => {
    let pending = Promise.resolve();
    const states = new Map();

    const send = (session, event, tool) => {
        if (typeof session !== "string" || !session) return;
        const stamp = tool ? `${event}:${tool}` : event;
        if (states.get(session) === stamp) return;
        states.set(session, stamp);
        if (states.size > 80) states.delete(states.keys().next().value);
        const relay = async () => {
            const child = Bun.spawn([executable, "agent-hook", profile, "opencode", event], {
                stdin: new TextEncoder().encode(JSON.stringify({session_id: session, tool_name: tool})),
                stdout: "ignore", stderr: "ignore",
                signal: AbortSignal.timeout(2000), windowsHide: true,
            });
            await child.exited;
        };
        pending = pending.then(relay).catch(() => {});
        return pending;
    };

    return {
        "chat.message": async ({sessionID}) => { await send(sessionID, "UserPromptSubmit"); },
        "tool.execute.before": async ({sessionID, tool}) => {
            await send(sessionID, "PreToolUse", tool);
        },
        event: async ({event}) => {
            const props = event.properties;
            switch (event.type) {
                case "session.created":
                    await send(props.info.id, "SessionStart");
                    break;
                case "session.status":
                    if (props.status.type === "idle") {
                        if (!["StopFailure", "Interrupt"].includes(states.get(props.sessionID))) {
                            await send(props.sessionID, "Stop");
                        }
                    } else if (!states.has(props.sessionID)) {
                        await send(props.sessionID, "UserPromptSubmit");
                    }
                    break;
                case "session.error":
                    await send(props.sessionID, props.error?.name === "MessageAbortedError" ? "Interrupt" : "StopFailure");
                    break;
                case "session.deleted":
                    await send(props.info.id, "SessionEnd");
                    break;
            }
        },
    };
};
