import { Channel } from "@tauri-apps/api/core"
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

export function hasLostVault(error: unknown): boolean {
    return hasCode(error, "vault_missing") || hasCode(error, "vault_unreadable")
}

type IpcResult<T> = { status: "ok"; data: T } | { status: "error"; error: unknown }

const sessionLostListeners = new Set<() => void>()

export function onSessionLost(listener: () => void): void {
    sessionLostListeners.add(listener)
}

function unwrapped<A extends unknown[], T>(
    command: (...args: A) => Promise<IpcResult<T>>,
): (...args: A) => Promise<T> {
    return async (...args) => {
        const result = await command(...args).catch((error: unknown) => {
            throw new IpcError("transport", String(error), null, { cause: error })
        })
        if (result.status === "ok") {
            return result.data
        }
        const error = errorFromPayload(result.error)
        if (error.code === "locked") {
            for (const listener of sessionLostListeners) {
                listener()
            }
        }
        throw error
    }
}

export const ipc = {
    listWallets: unwrapped(commands.listWallets),
    createSeedWallet: unwrapped(commands.createSeedWallet),
    importSeedWallet: unwrapped(commands.importSeedWallet),
    finishBackup: unwrapped(commands.finishBackup),
    previewAccount: unwrapped(commands.previewAccount),
    listImportedAccounts: unwrapped(commands.listImportedAccounts),
    unlockWallet: unwrapped(commands.unlockWallet),
    lockWallet: unwrapped(commands.lockWallet),
    changePassword: unwrapped(commands.changePassword),
    updateWallet: unwrapped(commands.updateWallet),
    deleteWallet: unwrapped(commands.deleteWallet),
    forgetWallet: unwrapped(commands.forgetWallet),
    getLockState: unwrapped(commands.getLockState),
    touchSession: unwrapped(commands.touchSession),
    listAddresses: unwrapped(commands.listAddresses),
    listMismatchedAddresses: unwrapped(commands.listMismatchedAddresses),
    listUnlistedKeys: unwrapped(commands.listUnlistedKeys),
    adoptKey: unwrapped(commands.adoptKey),
    deleteUnlistedKey: unwrapped(commands.deleteUnlistedKey),
    openAddressExplorer: unwrapped(commands.openAddressExplorer),
    addAddress: unwrapped(commands.addAddress),
    addAddressAt: unwrapped(commands.addAddressAt),
    createImportedAddress: unwrapped(commands.createImportedAddress),
    importPrivateKey: unwrapped(commands.importPrivateKey),
    setAddressLabel: unwrapped(commands.setAddressLabel),
    hasPendingSends: unwrapped(commands.hasPendingSends),
    deleteAddress: unwrapped(commands.deleteAddress),
    deleteKey: unwrapped(commands.deleteKey),
    readPaymentRequest: unwrapped(commands.readPaymentRequest),
    writePaymentLink: unwrapped(commands.writePaymentLink),
    readQrCode: unwrapped(commands.readQrCode),
    getXpub: unwrapped(commands.getXpub),
    getXpubForAddress: unwrapped(commands.getXpubForAddress),
    signMessage: unwrapped(commands.signMessage),
    findUsedAddresses: unwrapped(commands.findUsedAddresses),
    stopAddressSearch: unwrapped(commands.stopAddressSearch),
    listContacts: unwrapped(commands.listContacts),
    addContact: unwrapped(commands.addContact),
    updateContact: unwrapped(commands.updateContact),
    deleteContact: unwrapped(commands.deleteContact),
    saveContactsFile: unwrapped(commands.saveContactsFile),
    listTokens: unwrapped(commands.listTokens),
    searchTokens: unwrapped(commands.searchTokens),
    getTokenLogo: unwrapped(commands.getTokenLogo),
    inspectToken: unwrapped(commands.inspectToken),
    getTokenListing: unwrapped(commands.getTokenListing),
    drawTokenLogo: unwrapped(commands.drawTokenLogo),
    addToken: unwrapped(commands.addToken),
    updateToken: unwrapped(commands.updateToken),
    removeToken: unwrapped(commands.removeToken),
    setTokenHidden: unwrapped(commands.setTokenHidden),
    exportSeedPhrase: unwrapped(commands.exportSeedPhrase),
    exportSeedPassphrase: unwrapped(commands.exportSeedPassphrase),
    exportSeedEntropyHex: unwrapped(commands.exportSeedEntropyHex),
    exportAccountSeed: unwrapped(commands.exportAccountSeed),
    exportAccountViewKey: unwrapped(commands.exportAccountViewKey),
    exportPrivateKey: unwrapped(commands.exportPrivateKey),
    exportTxKey: unwrapped(commands.exportTxKey),
    setSecretScreen: unwrapped(commands.setSecretScreen),
    quoteFees: unwrapped(commands.quoteFees),
    prepareTx: unwrapped(commands.prepareTx),
    submitTx: unwrapped(commands.submitTx),
    quoteChange: unwrapped(commands.quoteChange),
    prepareChange: unwrapped(commands.prepareChange),
    deletePendingTx: unwrapped(commands.deletePendingTx),
    listTxs: unwrapped(commands.listTxs),
    resendTx: unwrapped(commands.resendTx),
    setTxNote: unwrapped(commands.setTxNote),
    saveHistoryFile: unwrapped(commands.saveHistoryFile),
    openTxExplorer: unwrapped(commands.openTxExplorer),
    listBalances: unwrapped(commands.listBalances),
    listBalanceTotals: unwrapped(commands.listBalanceTotals),
    listPrices: unwrapped(commands.listPrices),
    listPriceHistory: unwrapped(commands.listPriceHistory),
    getPriceChart: unwrapped(commands.getPriceChart),
    syncNow: unwrapped(commands.syncNow),
    listEnabledChains: unwrapped(commands.listEnabledChains),
    listLoadingChains: unwrapped(commands.listLoadingChains),
    listStaleChains: unwrapped(commands.listStaleChains),
    setChainEnabled: unwrapped(commands.setChainEnabled),
    setPollInterval: unwrapped(commands.setPollInterval),
    setRestoreHeight: unwrapped(commands.setRestoreHeight),
    setRestoreDate: unwrapped(commands.setRestoreDate),
    readHistoryAgain: unwrapped(commands.readHistoryAgain),
    listEndpoints: unwrapped(commands.listEndpoints),
    addEndpoint: unwrapped(commands.addEndpoint),
    deleteEndpointOverride: unwrapped(commands.deleteEndpointOverride),
    setEndpointEnabled: unwrapped(commands.setEndpointEnabled),
    setEndpointPinned: unwrapped(commands.setEndpointPinned),
    probeEndpoint: unwrapped(commands.probeEndpoint),
    trustEndpointKey: unwrapped(commands.trustEndpointKey),
    getSettings: unwrapped(commands.getSettings),
    setEtherscanApiKey: unwrapped(commands.setEtherscanApiKey),
    setTrongridApiKey: unwrapped(commands.setTrongridApiKey),
    setAutoLockMinutes: unwrapped(commands.setAutoLockMinutes),
    setPriceFeedEnabled: unwrapped(commands.setPriceFeedEnabled),
    setPriceChartEnabled: unwrapped(commands.setPriceChartEnabled),
    setFiatCurrency: unwrapped(commands.setFiatCurrency),
    setAmountEntry: unwrapped(commands.setAmountEntry),
    setProxy: unwrapped(commands.setProxy),
    setBackdrop: unwrapped(commands.setBackdrop),
    setReducedMotionEnabled: unwrapped(commands.setReducedMotionEnabled),
    setShownAsset: unwrapped(commands.setShownAsset),
    getAppVersion: unwrapped(commands.getAppVersion),
    getDataDir: unwrapped(commands.getDataDir),
    openDownloadPage: unwrapped(commands.openDownloadPage),
    getStartupStatus: unwrapped(commands.getStartupStatus),
    repairProxy: unwrapped(commands.repairProxy),
    getSystemRoute: unwrapped(commands.getSystemRoute),
    getWindowBackdrop: unwrapped(commands.getWindowBackdrop),
    getWindowControls: unwrapped(commands.getWindowControls),
    listChainMetadata: unwrapped(commands.listChainMetadata),
    listCoinMetadata: unwrapped(commands.listCoinMetadata),
    listAssetMetadata: unwrapped(commands.listAssetMetadata),
} satisfies Record<keyof typeof commands, unknown>

export async function attemptAndWait(action: string, call: () => Promise<unknown>): Promise<void> {
    try {
        await call()
    } catch (error) {
        if (import.meta.env.DEV) {
            reportError(new Error(`${action} was refused`, { cause: error }))
        }
    }
}

export function attempt(action: string, call: () => Promise<unknown>): void {
    void attemptAndWait(action, call)
}

export function progressChannel<T>(listener: (step: T) => void): Channel<T> {
    return new Channel(listener)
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

const IS_LINUX = navigator.userAgent.includes("Linux")

function writeSensitive(value: string): Promise<void> {
    return IS_LINUX ? writeSecret(value) : navigator.clipboard.writeText(value)
}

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

export function watchWindowState(onChange: (state: WindowState) => void): () => void {
    const handle = getCurrentWindow()
    let isDisposed = false

    function push(): void {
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
