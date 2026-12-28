import type { Amount, ChainId, TxCall, TxDirection, TxEntry } from "@/ipc/bindings.gen.ts"
import { isZeroAmount } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    assetKey,
    assetLabel,
    canAssetCarryData,
    chainMeta,
    formatAssetAmount,
} from "@/lib/chain.ts"
import { fiatValue, formatFiat, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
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

function isCancellation(row: TxEntry): boolean {
    return (
        row.replacedTxid !== null &&
        row.direction === "self" &&
        (chainMeta(assetChain(row.asset)).canPoolSources || isZeroAmount(row.amount))
    )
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
    if (isCancellation(row)) {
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

type TxListEntry =
    | { kind: "day"; key: string; label: string }
    | { kind: "tx"; key: string; row: TxEntry }

export function txListEntries(rows: readonly TxEntry[], now: Date): TxListEntry[] {
    const entries: TxListEntry[] = []
    let currentDay: string | null = null
    for (const row of rows) {
        const day = dayKey(row.timestampUnixSecs)
        if (day !== currentDay) {
            currentDay = day
            entries.push({
                kind: "day",
                key: `${day}:${txKey(row)}`,
                label: formatDay(row.timestampUnixSecs, now),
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

export function isAmountUnknown(row: TxEntry): boolean {
    return (
        (row.detection === "balance_delta" && row.outcome === "unknown") ||
        (row.direction === "incoming" &&
            row.paysFor === null &&
            row.confirmations <= 0 &&
            !hasNotRun(row) &&
            isZeroAmount(row.amount))
    )
}

export function shownAmount(row: TxEntry): Amount | null {
    return row.paysFor === null ? row.amount : row.fee
}

export function shownDirection(row: TxEntry): TxDirection {
    return row.paysFor === null ? row.direction : "outgoing"
}

export const UNSEEN_LABEL = "Not seen on the network"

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

export function describeIncomingTx(row: TxEntry, prices: Prices): string {
    if (isAmountUnknown(row)) {
        return `Amount pending - ${assetLabel(row.asset)}`
    }
    const price = isPriceStale(row.asset, prices) ? null : priceForAsset(row.asset, prices)
    const value = fiatValue(row.amount, assetDecimals(row.asset), price)
    const fiat = value === null ? "" : ` (${formatFiat(value, prices.currency)})`
    const txid = truncateMiddle(row.txid, TXID_HEAD_CHARS, TXID_TAIL_CHARS)
    return `${formatAssetAmount(row.amount, row.asset)}${fiat} - ${txid}`
}
