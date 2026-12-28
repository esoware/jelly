import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ReactNode } from "react"

import { Donut } from "@/features/wallet/donut.tsx"
import type { DonutSlice } from "@/features/wallet/donut.tsx"
import { NORMAL_FEE } from "@/features/wallet/fee-form.ts"
import { FeeSection, useFeeQuote } from "@/features/wallet/fee.tsx"
import { ReviewStep } from "@/features/wallet/send-review.tsx"
import { useSend } from "@/features/wallet/send-state.ts"
import type {
    AddressRecord,
    Amount,
    ChainId,
    FeeSelection,
    FiatCurrency,
    PendingChange,
    PreparedTx,
    TxEntry,
    TxId,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { amountToBigInt } from "@/lib/amount.ts"
import {
    assetChain,
    assetContract,
    assetDecimals,
    assetSymbol,
    chainMeta,
    chainName,
    explorerTxUrl,
    nativeAsset,
} from "@/lib/chain.ts"
import { appendClassName } from "@/lib/class-name.ts"
import { HISTORICAL_PRICE_NOTICE, fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"
import { dayKey, formatClock, formatDay } from "@/lib/format.ts"
import {
    TX_PROGRESS_LABELS,
    canBumpFee,
    canCancel,
    directionSign,
    hasNotRun,
    isAmountUnknown,
    isTakenBack,
    outcomeLabel,
    shownAmount,
    shownDirection,
    txProgress,
    txTitle,
} from "@/lib/tx.ts"
import { addressQueries } from "@/query/address.ts"
import { txPageQuery, txQueries } from "@/query/tx.ts"
import type { QuoteTarget } from "@/query/tx.ts"
import { useHistoricalPrice, usePrices } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import {
    Dialog,
    DialogBody,
    DialogDescription,
    DialogFooter,
    DialogFooterNote,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    DialogTransition,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { ExplorerActions } from "@/widgets/address.tsx"
import { CryptoAmount, FiatValue } from "@/widgets/amounts.tsx"
import { CopyButton, DetailList } from "@/widgets/copyable.tsx"

interface TxFiatValues {
    currency: FiatCurrency
    currentValue: bigint | null
    historicalValue: bigint | null
    isCurrentStale: boolean
}

function pastDayOf(row: TxEntry, prices: Prices): number | null {
    const isPast =
        row.confirmations > 0 &&
        row.timestampUnixSecs !== null &&
        row.timestampUnixSecs < prices.judgedAtUnixSecs &&
        dayKey(row.timestampUnixSecs) !== dayKey(prices.judgedAtUnixSecs)
    return isPast ? row.timestampUnixSecs : null
}

export function useTxFiat(row: TxEntry): TxFiatValues {
    const prices = usePrices()
    const historicalPrice = useHistoricalPrice(row.asset, prices.currency, pastDayOf(row, prices))
    const raw = isAmountUnknown(row) ? null : amountToBigInt(shownAmount(row))
    const signed = raw === null ? null : raw * directionSign(shownDirection(row))
    const decimals = assetDecimals(row.asset)

    return {
        currency: prices.currency,
        currentValue: fiatValue(signed, decimals, priceForAsset(row.asset, prices)),
        historicalValue: fiatValue(signed, decimals, historicalPrice),
        isCurrentStale: isPriceStale(row.asset, prices),
    }
}

interface TxAmountProps {
    row: TxEntry
    className?: string | undefined
}

export function TxAmount({ row, className }: TxAmountProps) {
    if (isAmountUnknown(row)) {
        return <span className={appendClassName("text-fg-faint", className)}>Amount pending</span>
    }
    return (
        <CryptoAmount
            amount={shownAmount(row)}
            asset={row.asset}
            direction={shownDirection(row)}
            className={className}
        />
    )
}

const MAX_STEP_SLICES = 6
const CONFIRMED_COLOR = "var(--color-ok)"
const REMAINING_COLOR = "var(--color-edge)"

function progressSlices(confirmations: number, settled: number): DonutSlice[] {
    if (settled > MAX_STEP_SLICES) {
        return [
            { id: "confirmed", weight: confirmations, color: CONFIRMED_COLOR },
            { id: "remaining", weight: settled - confirmations, color: REMAINING_COLOR },
        ]
    }
    return Array.from({ length: settled }, (_, step) => ({
        id: String(step),
        weight: 1,
        color: step < confirmations ? CONFIRMED_COLOR : REMAINING_COLOR,
    }))
}

interface ConfirmationMarkProps {
    chain: ChainId
    confirmations: number
}

export function ConfirmationMark({ chain, confirmations }: ConfirmationMarkProps) {
    const progress = txProgress(chain, confirmations)
    if (progress === "confirmed") {
        return null
    }
    const settled = chainMeta(chain).settledConfirmations
    return (
        <TooltipText
            content={
                progress === "pending"
                    ? "Not in a block yet"
                    : `${String(confirmations)} of ${String(settled)} confirmations`
            }
            render={<span className="flex shrink-0 self-center" />}
        >
            {progress === "pending" ? (
                <span className="size-icon-sm animate-pulse rounded-full border-2 border-warn motion-reduce:animate-none" />
            ) : (
                <Donut
                    slices={progressSlices(confirmations, settled)}
                    size="pie"
                    className="size-icon-sm"
                />
            )}
        </TooltipText>
    )
}

interface TxFactProps {
    label: string
    children: ReactNode
}

function TxFact({ label, children }: TxFactProps) {
    return (
        <div className="flex min-w-0 items-baseline gap-2">
            <span className="w-24 shrink-0 text-fg-faint">{label}</span>
            <span className="flex min-w-0 flex-1 items-start gap-1 text-fg-muted">{children}</span>
        </div>
    )
}

interface TxCopyFactProps {
    label: string
    values: readonly string[]
}

function TxCopyFact({ label, values }: TxCopyFactProps) {
    if (values.length === 0) {
        return null
    }
    return (
        <TxFact label={label}>
            <span className="flex min-w-0 flex-1 flex-col gap-1">
                {values.map((value) => (
                    <span key={value} className="flex min-w-0 items-start gap-1">
                        <span className="min-w-0 font-mono break-all select-text">{value}</span>
                        <CopyButton value={value} />
                    </span>
                ))}
            </span>
        </TxFact>
    )
}

interface TxCostProps {
    row: TxEntry
    amount: Amount
}

function TxCost({ row, amount }: TxCostProps) {
    const native = nativeAsset(assetChain(row.asset))
    const prices = usePrices()
    const pastDay = pastDayOf(row, prices)
    const historicalPrice = useHistoricalPrice(native, prices.currency, pastDay)
    const value = fiatValue(
        amount,
        assetDecimals(native),
        historicalPrice ?? priceForAsset(native, prices),
    )

    return (
        <span className="inline-flex flex-wrap items-baseline gap-x-1">
            <CryptoAmount amount={amount} asset={native} />
            {value === null ? null : (
                <FiatValue
                    value={value}
                    currency={prices.currency}
                    isStale={historicalPrice === null && isPriceStale(native, prices)}
                    notice={historicalPrice === null ? undefined : HISTORICAL_PRICE_NOTICE}
                />
            )}
            {value !== null && historicalPrice === null && pastDay !== null ? (
                <span className="text-fg-faint">at today&apos;s price</span>
            ) : null}
        </span>
    )
}

function statusText(row: TxEntry, chain: ChainId): string {
    return outcomeLabel(row) ?? TX_PROGRESS_LABELS[txProgress(chain, row.confirmations)]
}

function confirmationsText(row: TxEntry, chain: ChainId): string {
    const settled = chainMeta(chain).settledConfirmations
    return row.confirmations < settled
        ? `${String(row.confirmations)} of ${String(settled)}`
        : String(row.confirmations)
}

interface TxFactsProps {
    row: TxEntry
    ownRows: readonly AddressRecord[]
    isCancellable: boolean
    onBumpFee: () => void
    onCancel: () => void
}

function TxFacts({ row, ownRows, isCancellable, onBumpFee, onCancel }: TxFactsProps) {
    const chain = assetChain(row.asset)
    const fiat = useTxFiat(row)
    function addressesOf(ids: readonly number[]): string[] {
        return ids.flatMap((id) =>
            ownRows.filter((entry) => entry.id === id).map((entry) => entry.address),
        )
    }
    const counterparties = row.counterparty === null ? [] : [row.counterparty]
    const senders = addressesOf(row.senderIds)
    const receivers = addressesOf(row.receiverIds)
    const fromAddresses = row.direction === "incoming" ? counterparties : senders
    let toAddresses = counterparties
    if (row.direction === "incoming" || (row.direction === "self" && receivers.length > 0)) {
        toAddresses = receivers
    }
    const contract = assetContract(row.asset)
    const explorer = explorerTxUrl(chain, row.txid)
    const canBump = canBumpFee(row)
    const time =
        row.timestampUnixSecs === null
            ? "Time unavailable"
            : `${formatDay(row.timestampUnixSecs)} at ${formatClock(row.timestampUnixSecs)}`

    return (
        <div className="space-y-1 text-caption">
            <TxFact label="Chain">{chainName(chain)}</TxFact>
            {contract === null ? null : <TxCopyFact label="Token contract" values={[contract]} />}
            <TxCopyFact
                label="Transaction"
                values={
                    row.detection === "balance_delta" && row.outcome === "unknown" ? [] : [row.txid]
                }
            />
            {row.paysFor === null ? null : <TxCopyFact label="Speeds up" values={[row.paysFor]} />}
            <TxCopyFact label="From" values={fromAddresses} />
            <TxCopyFact label="To" values={toAddresses} />
            <TxFact label="Time">{time}</TxFact>
            <TxFact label="Status">
                <span className="flex items-baseline gap-1.5">
                    {hasNotRun(row) ? null : (
                        <ConfirmationMark chain={chain} confirmations={row.confirmations} />
                    )}
                    {statusText(row, chain)}
                </span>
            </TxFact>
            {row.confirmations > 0 ? (
                <TxFact label="Confirmations">{confirmationsText(row, chain)}</TxFact>
            ) : null}
            {row.height === null ? null : <TxFact label="Block">{String(row.height)}</TxFact>}
            {row.fee === null || row.outcome === "replaced" ? null : (
                <TxFact label="Network fee">
                    <TxCost row={row} amount={row.fee} />
                </TxFact>
            )}
            {row.rent === null ? null : (
                <TxFact label="Token account rent">
                    <TxCost row={row} amount={row.rent} />
                </TxFact>
            )}
            {fiat.currentValue === null && fiat.historicalValue === null ? null : (
                <>
                    <TxFact label="Value then">
                        {fiat.historicalValue === null ? (
                            "Not available"
                        ) : (
                            <FiatValue
                                value={fiat.historicalValue}
                                currency={fiat.currency}
                                notice={HISTORICAL_PRICE_NOTICE}
                                isSigned
                            />
                        )}
                    </TxFact>
                    <TxFact label="Value now">
                        {fiat.currentValue === null ? (
                            "Not available"
                        ) : (
                            <FiatValue
                                value={fiat.currentValue}
                                currency={fiat.currency}
                                isStale={fiat.isCurrentStale}
                                isSigned
                            />
                        )}
                    </TxFact>
                </>
            )}
            {row.detection === "balance_delta" ? (
                <TxFact label="Detail">Only the balance change was seen.</TxFact>
            ) : null}
            {isTakenBack(row) ? (
                <TxFact label="Detail">
                    The sender replaced this payment, or it expired before it was confirmed.
                </TxFact>
            ) : null}

            {explorer === null && !canBump && !isCancellable ? null : (
                <div className="flex flex-wrap gap-2 pt-1">
                    {explorer === null ? null : (
                        <ExplorerActions
                            url={explorer}
                            onOpen={() => ipc.openTxExplorer({ chain, value: row.txid })}
                        />
                    )}
                    {canBump ? (
                        <Button size="sm" variant="secondary" onClick={onBumpFee}>
                            <Icon name="speed" />
                            Bump fee
                        </Button>
                    ) : null}
                    {isCancellable ? (
                        <Button size="sm" variant="secondary" onClick={onCancel}>
                            <Icon name="close" />
                            Cancel
                        </Button>
                    ) : null}
                </div>
            )}
        </div>
    )
}

interface ReplacementCopy {
    title: string
    description: string
    amountLabel: string
}

const SPEED_UP_COPY: ReplacementCopy = {
    title: "Bump fee",
    description:
        "Pay a higher fee so this transaction confirms sooner. The review shows how the fee is paid before you sign.",
    amountLabel: "Amount",
}

const CANCEL_COPY: ReplacementCopy = {
    title: "Cancel transaction",
    description:
        "Send nothing to yourself in this transaction's place, so it never confirms. If it confirms first, the cancel never runs and costs nothing.",
    amountLabel: "Amount not sent",
}

const COIN_CANCEL_COPY: ReplacementCopy = {
    ...CANCEL_COPY,
    description:
        "Return this payment's coins to your wallet before it confirms. If the payment confirms first, the cancel never runs and costs nothing.",
}

function replacementCopy(replacement: PendingChange, chain: ChainId): ReplacementCopy {
    if (replacement === "speed_up") {
        return SPEED_UP_COPY
    }
    return chainMeta(chain).canPoolSources ? COIN_CANCEL_COPY : CANCEL_COPY
}

interface ReplacementStepProps {
    replacement: PendingChange
    row: TxEntry
    isBusy: boolean
    error: string | null
    onBack: () => void
    onSubmit: () => void
    children: ReactNode
}

function ReplacementStep({
    replacement,
    row,
    isBusy,
    error,
    onBack,
    onSubmit,
    children,
}: ReplacementStepProps) {
    const copy = replacementCopy(replacement, assetChain(row.asset))
    return (
        <DialogForm
            onSubmit={() => {
                if (!isBusy) {
                    onSubmit()
                }
            }}
        >
            <DialogHeader>
                <DialogTitle>{copy.title}</DialogTitle>
                <DialogDescription>{copy.description}</DialogDescription>
            </DialogHeader>

            <DialogBody>
                <DetailList
                    items={[
                        {
                            label: "Current fee",
                            value: (
                                <CryptoAmount
                                    amount={row.fee}
                                    asset={nativeAsset(assetChain(row.asset))}
                                    hasFiat
                                />
                            ),
                        },
                        {
                            label: copy.amountLabel,
                            value: <CryptoAmount amount={row.amount} asset={row.asset} hasFiat />,
                        },
                    ]}
                />
                {children}
            </DialogBody>

            <DialogFooter>
                {error === null ? null : <DialogFooterNote tone="danger">{error}</DialogFooterNote>}
                <Button variant="secondary" onClick={onBack}>
                    Back
                </Button>
                <Button type="submit" isLoading={isBusy}>
                    Review
                </Button>
            </DialogFooter>
        </DialogForm>
    )
}

const STEPS = ["details", "fee", "review"] as const

type Step = (typeof STEPS)[number]

interface ReplacementIntent {
    replacement: PendingChange
    txid: TxId
    fee: FeeSelection
}

function prepareReplacement(intent: ReplacementIntent): Promise<PreparedTx> {
    return ipc.prepareChange(intent.txid, intent.replacement, intent.fee)
}

interface TxDetailContentProps {
    opened: TxEntry
    addressId: number | null
    shouldNameNative: boolean
    onClose: () => void
}

function TxDetailContent({ opened, addressId, shouldNameNative, onClose }: TxDetailContentProps) {
    const { asset } = opened
    const chain = assetChain(asset)
    const current = useQuery({
        ...txQueries.page(txPageQuery({ chain, asset, addressId, txid: opened.txid })),
        staleTime: 0,
    })
    const row = current.data?.rows.at(0) ?? opened
    const ownRows = useQuery(addressQueries.list(chain)).data ?? []
    const isCancellable = canCancel(
        row,
        ownRows.map((entry) => entry.address),
    )
    const [chosenReplacement, setChosenReplacement] = useState<PendingChange | null>(null)

    const [fee, setFee] = useState<FeeSelection>(NORMAL_FEE)
    const txid: TxId = { chain, value: row.txid }

    const flow = useSend<ReplacementIntent>({
        prepare: prepareReplacement,
        prepareErrorTitle:
            chosenReplacement === "cancel"
                ? "Could not build the cancel"
                : "Could not build the replacement",
        onSubmitted: onClose,
    })

    const isOffered = chosenReplacement === "cancel" ? isCancellable : canBumpFee(row)
    const replacement = isOffered || flow.isBusy ? chosenReplacement : null
    const quoteTarget: QuoteTarget = { kind: "change", txid, change: replacement ?? "speed_up" }
    const feeQuote = useFeeQuote(quoteTarget, replacement === null ? null : fee)

    function begin(next: PendingChange): void {
        setFee(NORMAL_FEE)
        setChosenReplacement(next)
    }

    let step: Step = "details"
    let content: ReactNode = (
        <>
            <DialogHeader>
                <DialogTitle>{txTitle(row, assetSymbol(asset), shouldNameNative)}</DialogTitle>
                <DialogDescription>
                    <TxAmount row={row} />
                </DialogDescription>
            </DialogHeader>
            <DialogBody hasFooter={false}>
                <TxFacts
                    row={row}
                    ownRows={ownRows}
                    isCancellable={isCancellable}
                    onBumpFee={() => {
                        begin("speed_up")
                    }}
                    onCancel={() => {
                        begin("cancel")
                    }}
                />
            </DialogBody>
        </>
    )
    if (flow.isReviewing) {
        step = "review"
        content = (
            <ReviewStep
                flow={flow}
                isReturningCoins={chosenReplacement === "cancel" && chainMeta(chain).canPoolSources}
            />
        )
    } else if (replacement !== null) {
        step = "fee"
        content = (
            <ReplacementStep
                replacement={replacement}
                row={row}
                isBusy={flow.isBusy}
                error={flow.error}
                onBack={() => {
                    flow.reset()
                    setChosenReplacement(null)
                }}
                onSubmit={() => {
                    flow.start({ replacement, txid, fee })
                }}
            >
                <FeeSection
                    chain={chain}
                    target={quoteTarget}
                    fee={fee}
                    quote={feeQuote}
                    onFeeChange={setFee}
                />
            </ReplacementStep>
        )
    }

    return (
        <DialogTransition step={STEPS.indexOf(step)} isLocked={flow.isSubmitting}>
            {content}
        </DialogTransition>
    )
}

interface TxDetailDialogProps extends DialogStateProps {
    row: TxEntry | null
    addressId: number | null
    shouldNameNative: boolean
}

export function TxDetailDialog({
    open,
    onOpenChange,
    onOpenChangeComplete,
    row,
    addressId,
    shouldNameNative,
}: TxDetailDialogProps) {
    if (row === null) {
        return null
    }
    return (
        <Dialog open={open} onOpenChange={onOpenChange} onOpenChangeComplete={onOpenChangeComplete}>
            <DialogPopup>
                <TxDetailContent
                    opened={row}
                    addressId={addressId}
                    shouldNameNative={shouldNameNative}
                    onClose={() => {
                        onOpenChange(false)
                    }}
                />
            </DialogPopup>
        </Dialog>
    )
}
