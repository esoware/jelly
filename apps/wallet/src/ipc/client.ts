import { getCurrentWindow } from "@tauri-apps/api/window"
import { writeSecret, writeText } from "@tauri-apps/plugin-clipboard-manager"

import { commands } from "@/ipc/bindings.gen.ts"
import type {
    IpcErrorCode,
    IpcErrorDetail,
    IpcError as IpcErrorPayload,
} from "@/ipc/bindings.gen.ts"

const UNRECOGNIZED_DIAGNOSTIC = "IPC rejection was not an error payload"

export class IpcError extends Error {
    readonly code: IpcErrorCode | "transport" | "unrecognized"
    readonly detail: IpcErrorDetail | null

    constructor(
        code: IpcError["code"],
        message: string,
        detail: IpcErrorDetail | null,
        options?: ErrorOptions,
    ) {
        super(message, options)
        this.name = "IpcError"
        this.code = code
        this.detail = detail
    }
}

function isIpcErrorPayload(value: unknown): value is IpcErrorPayload {
    return (
        typeof value === "object" &&
        value !== null &&
        "code" in value &&
        typeof value.code === "string" &&
        "message" in value &&
        typeof value.message === "string" &&
        "detail" in value
    )
}

export function errorFromPayload(payload: unknown): IpcError {
    if (isIpcErrorPayload(payload)) {
        return new IpcError(payload.code, payload.message, payload.detail, { cause: payload })
    }
    const message =
        typeof payload === "string" && payload.length > 0 ? payload : UNRECOGNIZED_DIAGNOSTIC
    return new IpcError("unrecognized", message, null, { cause: payload })
}

export function hasCode(error: unknown, code: IpcErrorCode): boolean {
    return error instanceof IpcError && error.code === code
}

const sessionLostListeners = new Set<() => void>()

export function onSessionLost(listener: () => void): void {
    sessionLostListeners.add(listener)
}

type Command = (...args: never[]) => Promise<unknown>

function withIpcErrors(command: Command): Command {
    const argumentCount = command.length - 1
    return async (...args) => {
        args.splice(argumentCount)
        try {
            return await command(...args)
        } catch (error) {
            const failure =
                error instanceof Error
                    ? new IpcError("transport", String(error), null, { cause: error })
                    : errorFromPayload(error)
            if (failure.code === "locked") {
                for (const listener of sessionLostListeners) {
                    listener()
                }
            }
            throw failure
        }
    }
}

function wrapAll<T extends Record<string, Command>>(table: T): T
function wrapAll(table: Record<string, Command>): Record<string, Command> {
    return Object.fromEntries(
        Object.entries(table).map(([name, command]) => [name, withIpcErrors(command)]),
    )
}

export const ipc = wrapAll(commands)

export function attempt(action: string, call: () => Promise<unknown>): void {
    async function run(): Promise<void> {
        try {
            await call()
        } catch (error) {
            if (import.meta.env.DEV) {
                reportError(new Error(`${action} was refused`, { cause: error }))
            }
        }
    }
    void run()
}

interface EventChannel<T> {
    listen: (handler: (event: { payload: T }) => void) => Promise<unknown>
}

export function subscribe<T>(channel: EventChannel<T>, listener: (payload: T) => void): void {
    attempt("Event listener registration", () =>
        channel.listen((event) => {
            listener(event.payload)
        }),
    )
}

const writeSensitive = navigator.userAgent.includes("Linux")
    ? writeSecret
    : (value: string) => navigator.clipboard.writeText(value)

export async function copyToClipboard(value: string, isSensitive = false): Promise<boolean> {
    try {
        await (isSensitive ? writeSensitive(value) : writeText(value))
        return true
    } catch {
        return false
    }
}

function attemptWindowAction(action: string, call: () => Promise<unknown>): void {
    attempt(`Window action ${action}`, call)
}

export function setWindowTitle(title: string): void {
    attemptWindowAction("setTitle", () => getCurrentWindow().setTitle(title))
}

export function minimizeWindow(): void {
    attemptWindowAction("minimize", () => getCurrentWindow().minimize())
}

export function toggleMaximizeWindow(): void {
    attemptWindowAction("toggleMaximize", () => getCurrentWindow().toggleMaximize())
}

export function closeWindow(): void {
    attemptWindowAction("close", () => getCurrentWindow().close())
}

export function startWindowDrag(): void {
    attemptWindowAction("startDragging", () => getCurrentWindow().startDragging())
}

interface WindowState {
    isMaximized: boolean
    isFullscreen: boolean
}

const WINDOW_STATE_INTERVAL_MS = 100

export function watchWindowState(onChange: (state: WindowState) => void): () => void {
    const handle = getCurrentWindow()
    let isDisposed = false
    let isWaiting = false
    let isOutdated = false

    function push(): void {
        if (isWaiting) {
            isOutdated = true
            return
        }
        isWaiting = true
        isOutdated = false
        setTimeout(() => {
            isWaiting = false
            if (isOutdated && !isDisposed) {
                push()
            }
        }, WINDOW_STATE_INTERVAL_MS)
        attemptWindowAction("isMaximized and isFullscreen", async () => {
            const [isMaximized, isFullscreen] = await Promise.all([
                handle.isMaximized(),
                handle.isFullscreen(),
            ])
            if (!isDisposed) {
                onChange({ isMaximized, isFullscreen })
            }
        })
    }

    push()
    const unlisten = handle.onResized(() => {
        push()
    })

    return () => {
        isDisposed = true
        attemptWindowAction("onResized", async () => {
            const stop = await unlisten
            stop()
        })
    }
}
