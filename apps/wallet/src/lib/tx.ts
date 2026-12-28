import type {
    Amount,
    ChainId,
    KnownParty,
    TxCall,
    TxDirection,
    TxEntry,
} from "@/ipc/bindings.gen.ts"
import { amountToBigInt, isZeroAmount, pow10 } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    assetKey,
    canAssetCarryData,
    chainMeta,
    formatAssetAmount,
} from "@/lib/chain.ts"
import {
    CURRENCIES,
    PRICE_DECIMALS,
    fiatValue,
    formatFiat,
    isPriceStale,
    priceForAsset,
} from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"
import { dayKey, formatDay, truncateMiddle } from "@/lib/format.ts"

const TXID_HEAD_CHARS = 8
const TXID_TAIL_CHARS = 6

export const DIRECTION_TITLES: Record<TxDirection, string> = {
    incoming: "Received",
    outgoing: "Sent",
    self: "Self transfer",
}

const CALL_TITLES: Record<TxCall, string> = {
    approval: "Token approval",
    revocation: "Approval revoked",
}

function isContractCall(row: TxEntry): boolean {
    return (
        canAssetCarryData(row.asset) &&
        row.paysFor === null &&
        row.direction === "outgoing" &&
        row.outcome === "success" &&
        row.confirmations > 0 &&
        isZeroAmount(row.amount)
    )
}

export function txTitle(row: TxEntry, symbol: string, shouldNameNative: boolean): string {
    if (row.call !== null) {
        return CALL_TITLES[row.call]
    }
    if (row.isCancel) {
        return "Cancellation"
    }
    if (isContractCall(row)) {
        return "Contract call"
    }
    const title = row.paysFor === null ? DIRECTION_TITLES[row.direction] : "Speed-up"
    return row.asset.kind === "token" || shouldNameNative ? `${title} ${symbol}` : title
}

export const DIRECTION_PARTIES: Record<TxDirection, string> = {
    incoming: "From",
    outgoing: "To",
    self: "Between",
}

export function partyName(party: KnownParty | null): string | null {
    return party === null ? null : (party.name ?? "Your address")
}

export const TX_DIRECTIONS: readonly TxDirection[] = ["incoming", "outgoing", "self"]

export function isTxDirection(value: string): value is TxDirection {
    return Object.hasOwn(DIRECTION_TITLES, value)
}

export function directionSign(direction: TxDirection): bigint {
    return direction === "outgoing" ? -1n : 1n
}

function txKey(row: TxEntry): string {
    return `${row.txid}:${assetKey(row.asset)}`
}

type TxProgress = "pending" | "confirming" | "confirmed"

export const TX_PROGRESS_LABELS: Record<TxProgress, string> = {
    pending: "Pending",
    confirming: "Confirming",
    confirmed: "Confirmed",
}

export function txProgress(chain: ChainId, confirmations: number): TxProgress {
    if (confirmations <= 0) {
        return "pending"
    }
    return confirmations < chainMeta(chain).settledConfirmations ? "confirming" : "confirmed"
}

const PENDING_GROUP = "pending"

type TxListEntry =
    | { kind: "day"; key: string; label: string }
    | { kind: "tx"; key: string; row: TxEntry }

export function txListEntries(rows: readonly TxEntry[], now: Date): TxListEntry[] {
    const entries: TxListEntry[] = []
    let currentDay: string | null = null
    for (const row of rows) {
        const isPending = isPendingSend(row)
        const day = isPending ? PENDING_GROUP : dayKey(row.timestampUnixSecs)
        if (day !== currentDay) {
            currentDay = day
            entries.push({
                kind: "day",
                key: `${day}:${txKey(row)}`,
                label: isPending ? "Pending" : formatDay(row.timestampUnixSecs, now),
            })
        }
        entries.push({ kind: "tx", key: txKey(row), row })
    }
    return entries
}

export function outcomeLabel(row: TxEntry): string | null {
    switch (row.outcome) {
        case "failed": {
            return "Failed"
        }
        case "replaced": {
            return isTakenBack(row) ? "Not received" : "Replaced"
        }
        case "success":
        case "unknown": {
            return null
        }
    }
}

export function isTakenBack(row: TxEntry): boolean {
    return row.outcome === "replaced" && row.direction === "incoming"
}

export function hasNotRun(row: TxEntry): boolean {
    return outcomeLabel(row) !== null
}

export function isBalanceChange(row: TxEntry): boolean {
    return row.detection === "balance_delta" && row.outcome === "unknown"
}

export function shownAmount(row: TxEntry): Amount | null {
    return row.paysFor === null ? row.amount : row.fee
}

export function shownDirection(row: TxEntry): TxDirection {
    return row.paysFor === null ? row.direction : "outgoing"
}

export const UNSEEN_LABEL = "Not seen on the network"

export const LOOKALIKE_LABEL = "Lookalike address"

export function isPendingSend(row: TxEntry): boolean {
    return (
        row.confirmations <= 0 &&
        !hasNotRun(row) &&
        (row.direction === "outgoing" || row.direction === "self")
    )
}

export function canBumpFee(row: TxEntry): boolean {
    return isPendingSend(row) && chainMeta(assetChain(row.asset)).canBumpFee
}

function isWithinWallet(row: TxEntry, ownAddresses: readonly string[]): boolean {
    return (
        row.direction === "self" ||
        (row.counterparty !== null && ownAddresses.includes(row.counterparty))
    )
}

export function canCancel(row: TxEntry, ownAddresses: readonly string[]): boolean {
    const chain = chainMeta(assetChain(row.asset))
    return (
        isPendingSend(row) &&
        chain.canCancel &&
        !(chain.canPoolSources && isWithinWallet(row, ownAddresses))
    )
}

function freshValue(row: TxEntry, prices: Prices): bigint | null {
    const price = isPriceStale(row.asset, prices) ? null : priceForAsset(row.asset, prices)
    return fiatValue(row.amount, assetDecimals(row.asset), price)
}

export function isWorthAnnouncing(row: TxEntry, prices: Prices): boolean {
    if (row.direction !== "incoming" || hasNotRun(row) || row.lookalikeOf !== null) {
        return false
    }
    const amount = BigInt(row.amount)
    const isDust =
        row.asset.kind === "native"
            ? amount <= 1n || amount <= (amountToBigInt(row.fee) ?? 0n)
            : amount === 0n
    const value = freshValue(row, prices)
    const smallestValue = pow10(PRICE_DECIMALS - CURRENCIES[prices.currency].fractionDigits)
    return !isDust && (value === null || value >= smallestValue)
}

export function describeIncomingTx(row: TxEntry, prices: Prices): string {
    const value = freshValue(row, prices)
    const fiat = value === null ? "" : ` (${formatFiat(value, prices.currency)})`
    const amount = `${formatAssetAmount(row.amount, row.asset)}${fiat}`
    return isBalanceChange(row)
        ? amount
        : `${amount} - ${truncateMiddle(row.txid, TXID_HEAD_CHARS, TXID_TAIL_CHARS)}`
}
