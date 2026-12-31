import { hashKey } from "@tanstack/react-query"
import type { QueryClient, QueryKey } from "@tanstack/react-query"
import type { RegisteredRouter } from "@tanstack/react-router"

import { events } from "@/ipc/bindings.gen.ts"
import type { ChainId, DetectedTx, LockState, StartupStatus } from "@/ipc/bindings.gen.ts"
import { attempt, hasCode, ipc, onSessionLost, subscribe } from "@/ipc/client.ts"
import { installCustomTokens } from "@/lib/chain.ts"
import { SECONDS_PER_DAY, unixSecondsOf } from "@/lib/format.ts"
import { isHiddenAsset } from "@/lib/token.ts"
import { describeIncomingTx, txKey } from "@/lib/tx.ts"
import { addressKeys, addressQueries } from "@/query/address.ts"
import { appQueries } from "@/query/app.ts"
import { chainQueries } from "@/query/chain.ts"
import { contactQueries } from "@/query/contact.ts"
import { loadPriceHistory, loadPrices, moneyKeys, moneyQueries } from "@/query/money.ts"
import { settingQueries } from "@/query/setting.ts"
import { tokenQueries } from "@/query/token.ts"
import { txKeys, txPageQuery, txQueries } from "@/query/tx.ts"
import { ensureLockState, walletKeys, walletQueries } from "@/query/wallet.ts"
import { currentPrices, recordStartupStatus, resetQuotes, setPrices } from "@/store.ts"
import { REDUCED_MOTION_ATTRIBUTE } from "@/ui/motion.ts"
import { notify } from "@/ui/toast.tsx"

async function prefetchSession(client: QueryClient): Promise<void> {
    void Promise.allSettled([
        client.query(walletQueries.all()),
        client.query(settingQueries.all()),
        client.query(contactQueries.all()),
        client.query(tokenQueries.all()),
        client.query(moneyQueries.balances()),
        client.query(moneyQueries.totals()),
        client.query(chainQueries.loading()),
        client.query(chainQueries.stale()),
    ])

    let chains: readonly ChainId[] = []
    try {
        chains = await client.query(chainQueries.enabled())
    } catch {}

    void Promise.allSettled(
        chains.flatMap((chain) => [
            client.query(addressQueries.list(chain)),
            client.infiniteQuery(txQueries.stream(txPageQuery({ chain }))),
        ]),
    )
}

const INVALIDATE_DEBOUNCE_MS = 250
const NETWORK_RETURN_COOLDOWN_MS = 10_000
const NETWORK_RETRY_DELAYS_MS = [1000, 5000]
const KEPT_ON_LOCK_HASHES = new Set([
    hashKey(walletQueries.lockState().queryKey),
    hashKey(walletQueries.all().queryKey),
    hashKey(appQueries.version().queryKey),
    hashKey(appQueries.dataDir().queryKey),
    hashKey(settingQueries.all().queryKey),
])

const NEWS_CONFIRMATIONS = 1000

const MAX_INCOMING_TOASTS = 3

function isNews({ timestampUnixSecs, confirmations }: DetectedTx): boolean {
    return timestampUnixSecs === null
        ? confirmations < NEWS_CONFIRMATIONS
        : unixSecondsOf(Date.now()) - timestampUnixSecs < SECONDS_PER_DAY
}

async function announceIncoming(
    client: QueryClient,
    chain: ChainId,
    detected: readonly DetectedTx[],
): Promise<void> {
    const lockKey = walletQueries.lockState().queryKey
    const lock = client.getQueryData(lockKey)
    if (lock?.kind !== "unlocked") {
        return
    }
    try {
        const tokens = await client.query(tokenQueries.all())
        const news = detected.filter((tx) => isNews(tx) && !isHiddenAsset(tx.asset, tokens))
        const [txid, ...otherTxids] = new Set(news.map((tx) => tx.txid.value))
        if (txid === undefined) {
            return
        }
        const query = txPageQuery({ chain, txid: otherTxids.length === 0 ? txid : null })
        const page = await ipc.listTxs(query)
        if (client.getQueryData(lockKey) !== lock) {
            return
        }
        const newsKeys = new Set(news.map((tx) => txKey({ txid: tx.txid.value, asset: tx.asset })))
        const prices = currentPrices()
        const descriptions = page.rows
            .filter((row) => newsKeys.has(txKey(row)))
            .flatMap((row) => describeIncomingTx(row, prices) ?? [])
            .slice(0, MAX_INCOMING_TOASTS)
        for (const description of descriptions.toReversed()) {
            notify.success("Incoming transaction", description)
        }
    } catch {}
}

async function loadStartupStatus(client: QueryClient): Promise<void> {
    let status: StartupStatus
    try {
        status = await ipc.getStartupStatus()
        recordStartupStatus(status)
    } catch {
        return
    }
    if (status.kind !== "starting") {
        return
    }
    try {
        await client.query({ ...walletQueries.lockState(), staleTime: 0, retry: false })
    } catch {}
    await loadStartupStatus(client)
}

async function followLockState(router: RegisteredRouter, state: LockState): Promise<void> {
    const routeIds = new Set(router.state.matches.map((match) => match.routeId))
    const hasLostSession =
        state.kind === "locked" &&
        (routeIds.has("/_unlocked") || (routeIds.has("/setup") && state.reason !== "requested"))
    if (hasLostSession) {
        await router.navigate({ to: "/unlock", replace: true })
    } else if (state.kind === "unlocked" && routeIds.has("/unlock")) {
        await router.navigate({ to: "/wallet", replace: true })
    }
}

async function retireSession(
    client: QueryClient,
    router: RegisteredRouter,
    state: LockState,
): Promise<void> {
    try {
        await followLockState(router, state)
    } finally {
        client.removeQueries({ predicate: (query) => !KEPT_ON_LOCK_HASHES.has(query.queryHash) })
        client.getMutationCache().clear()
        installCustomTokens([])
        resetQuotes()
    }
}

function startUnlockedSession(client: QueryClient): void {
    void prefetchSession(client)
    void loadPrices()
}

function applyLockState(client: QueryClient, router: RegisteredRouter, state: LockState): void {
    client.setQueryData(walletQueries.lockState().queryKey, state)

    if (state.kind === "locked") {
        if (state.reason === "idle") {
            notify.warning("The wallet locked automatically", "Unlock the wallet to continue.")
        }
        void retireSession(client, router, state)
        return
    }

    void client.invalidateQueries({ queryKey: walletKeys.root, refetchType: "none" })
    client.setQueryData(
        settingQueries.all().queryKey,
        (settings) => settings && { ...settings, lastWalletId: state.walletId },
    )
    startUnlockedSession(client)
    void followLockState(router, state)
}

async function resyncLockState(client: QueryClient, router: RegisteredRouter): Promise<void> {
    const key = walletQueries.lockState().queryKey
    await client.invalidateQueries({ queryKey: key })
    const state = client.getQueryData(key)
    if (state?.kind === "locked") {
        await retireSession(client, router, state)
    } else if (state !== undefined) {
        await followLockState(router, state)
    }
}

async function resumeSession(client: QueryClient): Promise<void> {
    const lock = await ensureLockState(client)
    if (lock?.kind === "unlocked") {
        startUnlockedSession(client)
    }
}

function retryFailures(client: QueryClient): void {
    attempt("Network return", () => ipc.networkReturned())
    void client.refetchQueries(
        { type: "active", predicate: ({ state }) => state.status === "error" },
        { cancelRefetch: false },
    )
}

function watchNetworkReturn(client: QueryClient): void {
    let returnedAtMs = Number.NEGATIVE_INFINITY
    window.addEventListener("online", () => {
        const nowMs = performance.now()
        if (nowMs - returnedAtMs < NETWORK_RETURN_COOLDOWN_MS) {
            return
        }
        returnedAtMs = nowMs
        for (const delayMs of NETWORK_RETRY_DELAYS_MS) {
            setTimeout(() => {
                retryFailures(client)
            }, delayMs)
        }
    })
}

export function startSession(client: QueryClient, router: RegisteredRouter): void {
    const scheduledHashes = new Set<string>()

    function scheduleInvalidation(key: QueryKey): void {
        const hash = hashKey(key)
        if (scheduledHashes.has(hash)) {
            return
        }
        scheduledHashes.add(hash)
        const timer = setInterval(() => {
            if (client.isFetching({ queryKey: key }) > 0) {
                return
            }
            clearInterval(timer)
            scheduledHashes.delete(hash)
            void client.invalidateQueries({ queryKey: key })
        }, INVALIDATE_DEBOUNCE_MS)
    }

    subscribe(events.balanceChanged, (chain) => {
        scheduleInvalidation(moneyKeys.root)
        scheduleInvalidation(addressQueries.list(chain).queryKey)
        scheduleInvalidation([...txKeys.quotes, chain])
    })

    subscribe(events.txsDetected, (txs) => {
        scheduleInvalidation(txKeys.root)
        scheduleInvalidation(moneyKeys.root)
        for (const [chain, detected] of Map.groupBy(txs, (tx) => tx.txid.chain)) {
            scheduleInvalidation(addressQueries.list(chain).queryKey)
            void announceIncoming(client, chain, detected)
        }
    })

    subscribe(events.txUpdated, (chain) => {
        scheduleInvalidation(txKeys.root)
        scheduleInvalidation(moneyKeys.root)
        if (chain === null) {
            scheduleInvalidation(addressKeys.root)
            scheduleInvalidation(txKeys.quotes)
        } else {
            scheduleInvalidation([...txKeys.quotes, chain])
        }
    })

    subscribe(events.txConfirmed, () => {
        scheduleInvalidation(txKeys.root)
    })

    subscribe(events.loadingChainsChanged, () => {
        scheduleInvalidation(chainQueries.loading().queryKey)
    })

    subscribe(events.staleChainsChanged, () => {
        scheduleInvalidation(chainQueries.stale().queryKey)
        void client.refetchQueries(
            {
                queryKey: txKeys.quotes,
                type: "active",
                predicate: ({ state }) =>
                    hasCode(state.error, "endpoints_down") || hasCode(state.error, "rpc"),
            },
            { cancelRefetch: false },
        )
    })

    subscribe(events.startupChanged, recordStartupStatus)

    subscribe(events.pricesChanged, setPrices)
    subscribe(events.priceHistoryChanged, () => {
        void loadPriceHistory()
    })

    subscribe(events.lockChanged, (state) => {
        applyLockState(client, router, state)
    })

    onSessionLost(() => {
        void resyncLockState(client, router)
    })

    const settingsKey = settingQueries.all().queryKey
    const settingsHash = hashKey(settingsKey)
    client.getQueryCache().subscribe((event) => {
        if (event.query.queryHash !== settingsHash) {
            return
        }
        const settings = client.getQueryData(settingsKey)
        if (settings !== undefined) {
            document.documentElement.toggleAttribute(
                REDUCED_MOTION_ATTRIBUTE,
                settings.isReducedMotionEnabled,
            )
        }
    })

    void Promise.allSettled([
        client.query(appQueries.version()),
        client.query(appQueries.dataDir()),
        client.query(settingQueries.all()),
    ])
    void loadStartupStatus(client)
    void resumeSession(client)
    watchNetworkReturn(client)
}
