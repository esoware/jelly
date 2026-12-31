import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ReactNode } from "react"

import { ContactDialog } from "@/features/wallet/contacts.tsx"
import type { Payee } from "@/features/wallet/contacts.tsx"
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
import { HISTORICAL_PRICE_NOTICE, fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import { dayKey, formatClock, formatDay } from "@/lib/format.ts"
import {
    TX_PROGRESS_LABELS,
    UNSEEN_LABEL,
    canBumpFee,
    canCancel,
    directionSign,
    hasNotRun,
    isBalanceChange,
    isPendingSend,
    outcomeLabel,
    partyName,
    shownAmount,
    shownDirection,
    txProgress,
    txTitle,
} from "@/lib/tx.ts"
import { addressQueries } from "@/query/address.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys, txPageQuery, txQueries } from "@/query/tx.ts"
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
    useDialogPayload,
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
    historicalUnixSecs: number | null
}

export function useTxFiat(row: TxEntry): TxFiatValues {
    const prices = usePrices()
    const isPreviousDay =
        row.confirmations > 0 &&
        row.timestampUnixSecs !== null &&
        row.timestampUnixSecs < prices.judgedAtUnixSecs &&
        dayKey(row.timestampUnixSecs) !== dayKey(prices.judgedAtUnixSecs)
    const historicalUnixSecs = isPreviousDay ? row.timestampUnixSecs : null
    const historicalPrice = useHistoricalPrice(row.asset, prices.currency, historicalUnixSecs)
    const raw = hasNotRun(row) ? null : amountToBigInt(shownAmount(row))
    const signed = raw === null ? null : raw * directionSign(shownDirection(row))
    const decimals = assetDecimals(row.asset)

    return {
        currency: prices.currency,
        currentValue: fiatValue(signed, decimals, priceForAsset(row.asset, prices)),
        historicalValue: fiatValue(signed, decimals, historicalPrice),
        isCurrentStale: isPriceStale(row.asset, prices),
        historicalUnixSecs,
    }
}

interface TxAmountProps {
    row: TxEntry
}

export function TxAmount({ row }: TxAmountProps) {
    return (
        <CryptoAmount
            amount={shownAmount(row)}
            asset={row.asset}
            direction={shownDirection(row)}
            className={hasNotRun(row) ? "text-fg-faint line-through" : undefined}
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
                <span className="size-icon-sm animate-pulse rounded-full border-2 border-warn motion-reduce:animate-none window-inactive:animate-none" />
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
    name?: string | null | undefined
}

function TxCopyFact({ label, values, name }: TxCopyFactProps) {
    if (values.length === 0) {
        return null
    }
    return (
        <TxFact label={label}>
            <span className="flex min-w-0 flex-1 flex-col gap-1">
                {name}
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
    label: string
    chain: ChainId
    amount: Amount
    fiat: TxFiatValues
}

function TxCost({ label, chain, amount, fiat }: TxCostProps) {
    const { currency, historicalUnixSecs } = fiat
    const native = nativeAsset(chain)
    const historicalPrice = useHistoricalPrice(native, currency, historicalUnixSecs)
    const historicalValue = fiatValue(amount, assetDecimals(native), historicalPrice)
    return (
        <TxFact label={label}>
            <CryptoAmount amount={amount} asset={native} hasFiat={historicalUnixSecs === null} />
            {historicalValue === null ? null : (
                <FiatValue
                    value={historicalValue}
                    currency={currency}
                    notice={HISTORICAL_PRICE_NOTICE}
                />
            )}
        </TxFact>
    )
}

function statusText(row: TxEntry, chain: ChainId): string {
    return row.isUnseen
        ? UNSEEN_LABEL
        : (outcomeLabel(row) ?? TX_PROGRESS_LABELS[txProgress(chain, row.confirmations)])
}

function confirmationsText(row: TxEntry, chain: ChainId): string {
    const settled = chainMeta(chain).settledConfirmations
    return row.confirmations < settled
        ? `${String(row.confirmations)} of ${String(settled)}`
        : String(row.confirmations)
}

interface TxFactsProps {
    row: TxEntry
    onBumpFee: () => void
    onCancel: () => void
}

function TxFacts({ row, onBumpFee, onCancel }: TxFactsProps) {
    const chain = assetChain(row.asset)
    const { hasDestinationTags } = chainMeta(chain)
    const isPlaceholder = isBalanceChange(row)
    const contactDialog = useDialogPayload<Payee>()
    const resend = useIpcMutation({
        mutationFn: () => ipc.resendTx({ chain, value: row.txid }),
        errorTitle: "Could not send the payment again",
        invalidates: [txKeys.root],
        successToast: "The payment was sent again",
    })
    const fiat = useTxFiat(row)
    const ownAddresses = useQuery(addressQueries.list(chain))
    const ownRowsById = new Map(ownAddresses.data?.map((entry) => [entry.id, entry]))
    function rowsOf(ids: readonly number[]): AddressRecord[] {
        return ids.flatMap((id) => ownRowsById.get(id) ?? [])
    }
    const counterparties = row.counterparty === null ? [] : [row.counterparty]
    const name = partyName(row.party)
    const receiverRows = rowsOf(row.receiverIds)
    const receiverLabels = receiverRows.flatMap((entry) => entry.label ?? [])
    const [fromName, toName] =
        row.direction === "incoming" ? [name, receiverLabels.join(", ")] : [null, name]
    const senders = rowsOf(row.senderIds).map((entry) => entry.address)
    const receivers = receiverRows.map((entry) => entry.address)
    const fromAddresses = row.direction === "incoming" ? counterparties : senders
    let toAddresses = counterparties
    if (row.direction === "incoming" || (row.direction === "self" && receivers.length > 0)) {
        toAddresses = receivers
    }
    const newPayee =
        row.direction === "outgoing" && row.call === null && name === null ? row.counterparty : null
    const contract = assetContract(row.asset)
    const explorer = explorerTxUrl(chain, row.txid)
    const canBump = canBumpFee(row)
    const isCancellable = canCancel(row)
    const time =
        row.timestampUnixSecs === null
            ? "Time unavailable"
            : `${formatDay(row.timestampUnixSecs)} at ${formatClock(row.timestampUnixSecs)}`

    return (
        <div className="space-y-1 text-caption">
            <TxFact label="Chain">{chainName(chain)}</TxFact>
            {contract === null ? null : <TxCopyFact label="Token contract" values={[contract]} />}
            <TxCopyFact label="Transaction" values={isPlaceholder ? [] : [row.txid]} />
            {row.paysFor === null ? null : <TxCopyFact label="Speeds up" values={[row.paysFor]} />}
            {row.replacedTxid === null ? null : (
                <TxCopyFact label="Replaces" values={[row.replacedTxid]} />
            )}
            <TxCopyFact label="From" values={fromAddresses} name={fromName} />
            <TxCopyFact label="To" values={toAddresses} name={toName} />
            {row.reference === null || row.reference === "" ? null : (
                <TxFact label={hasDestinationTags ? "Destination tag" : "Comment"}>
                    <bdi className="min-w-0 wrap-anywhere select-text">{row.reference}</bdi>
                </TxFact>
            )}
            <TxFact label={isPlaceholder ? "Seen" : "Time"}>{time}</TxFact>
            <TxFact label="Status">
                <span className="flex items-baseline gap-1.5">
                    {hasNotRun(row) ? null : (
                        <ConfirmationMark chain={chain} confirmations={row.confirmations} />
                    )}
                    {statusText(row, chain)}
                </span>
            </TxFact>
            {row.confirmations > 0 && !isPlaceholder ? (
                <TxFact label="Confirmations">{confirmationsText(row, chain)}</TxFact>
            ) : null}
            {row.height === null || isPlaceholder ? null : (
                <TxFact label="Block">{String(row.height)}</TxFact>
            )}
            {row.fee === null || row.outcome === "replaced" ? null : (
                <TxCost label="Network fee" chain={chain} amount={row.fee} fiat={fiat} />
            )}
            {row.rent === null ? null : (
                <TxCost label="Token account rent" chain={chain} amount={row.rent} fiat={fiat} />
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
                                isSigned={row.direction !== "self"}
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
                                isSigned={row.direction !== "self"}
                            />
                        )}
                    </TxFact>
                </>
            )}
            {row.detection === "balance_delta" ? (
                <TxFact label="Detail">Only the balance change was seen.</TxFact>
            ) : null}
            {row.isUnseen ? (
                <TxFact label="Detail">
                    No server has shown this payment for a while. It can still go through, so do not
                    resend it if you have paid another way since.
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
                    {row.canResend ? (
                        <Button
                            size="sm"
                            variant="secondary"
                            isLoading={resend.isPending}
                            onClick={() => {
                                resend.mutate()
                            }}
                        >
                            <Icon name="send" />
                            Resend
                        </Button>
                    ) : null}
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
                    {newPayee === null ? null : (
                        <Button
                            size="sm"
                            variant="secondary"
                            onClick={() => {
                                contactDialog.show({
                                    address: newPayee,
                                    reference: row.reference,
                                })
                            }}
                        >
                            <Icon name="contacts" />
                            Save contact...
                        </Button>
                    )}
                </div>
            )}
            {contactDialog.payload === null ? null : (
                <ContactDialog
                    key={contactDialog.key}
                    {...contactDialog.props}
                    contact={null}
                    chains={[chain]}
                    defaultChain={chain}
                    defaultPayee={contactDialog.payload}
                />
            )}
        </div>
    )
}

const REPLACEMENT_COPY = {
    speed_up: {
        title: "Bump fee",
        description:
            "Pay a higher fee so this transaction confirms sooner. The review shows how the fee is paid before you sign.",
        amountLabel: "Amount",
    },
    cancel: {
        title: "Cancel transaction",
        description:
            "Keep the funds with a transaction that takes this one's place, so it never confirms. If it confirms first, the cancel never runs and costs nothing.",
        amountLabel: "Amount not sent",
    },
} as const satisfies Record<
    PendingChange,
    { title: string; description: string; amountLabel: string }
>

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
    const copy = REPLACEMENT_COPY[replacement]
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
        gcTime: 0,
    })
    const row = current.data?.rows.at(0) ?? opened
    const [replacement, setReplacement] = useState<PendingChange | null>(null)

    const [fee, setFee] = useState<FeeSelection>(NORMAL_FEE)
    const txid: TxId = { chain, value: row.txid }
    const quoteTarget: QuoteTarget = { kind: "change", txid, change: replacement ?? "speed_up" }
    const flow = useSend<ReplacementIntent>({
        prepare: (intent) => ipc.prepareChange(intent.txid, intent.replacement, intent.fee),
        prepareErrorTitle:
            replacement === "cancel"
                ? "Could not build the cancel"
                : "Could not build the replacement",
        onSubmitted: onClose,
    })
    const quotedFee = replacement === null ? null : fee
    const feeQuote = useFeeQuote(quoteTarget, quotedFee, !flow.isReviewing)

    function begin(next: PendingChange): void {
        setFee(NORMAL_FEE)
        setReplacement(next)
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
                isReturningCoins={replacement === "cancel" && chainMeta(chain).canPoolSources}
            />
        )
    } else if (replacement !== null && (flow.isBusy || isPendingSend(row))) {
        step = "fee"
        content = (
            <ReplacementStep
                replacement={replacement}
                row={row}
                isBusy={flow.isBusy}
                error={flow.error}
                onBack={() => {
                    flow.reset()
                    setReplacement(null)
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
