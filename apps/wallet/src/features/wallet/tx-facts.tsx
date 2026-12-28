import { useState } from "react"
import type { ReactNode } from "react"

import { ContactDialog } from "@/features/wallet/contacts.tsx"
import type { Payee } from "@/features/wallet/contacts.tsx"
import { ConfirmationMark, pastDayOf, useTxFiat } from "@/features/wallet/tx-parts.tsx"
import type { AddressRecord, Amount, ChainId, TxEntry, TxId } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import {
    assetChain,
    assetContract,
    assetDecimals,
    chainMeta,
    chainName,
    explorerTxUrl,
    nativeAsset,
} from "@/lib/chain.ts"
import { describeResendFailure } from "@/lib/failure.ts"
import { HISTORICAL_PRICE_NOTICE, fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import { formatClock, formatDay, trimmedOrNull } from "@/lib/format.ts"
import {
    TX_PROGRESS_LABELS,
    UNSEEN_LABEL,
    canBumpFee,
    hasNotRun,
    isBalanceChange,
    isTakenBack,
    outcomeLabel,
    partyName,
    txProgress,
} from "@/lib/tx.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import { useHistoricalPrice, usePrices } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { FormDialog, useDialogPayload } from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { ExplorerActions } from "@/widgets/address.tsx"
import { CryptoAmount, FiatValue } from "@/widgets/amounts.tsx"
import { CopyButton, DetailList } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { SecretRevealDialog } from "@/widgets/secret-reveal.tsx"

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

function TxCopyFact({ label, values, name = null }: TxCopyFactProps) {
    if (values.length === 0) {
        return null
    }
    return (
        <TxFact label={label}>
            <span className="flex min-w-0 flex-1 flex-col gap-1">
                {name === null ? null : <span className="wrap-anywhere text-fg">{name}</span>}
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

interface TxTextFactProps {
    label: string
    text: string
}

function TxTextFact({ label, text }: TxTextFactProps) {
    return (
        <TxFact label={label}>
            <bdi className="min-w-0 wrap-anywhere whitespace-pre-wrap select-text">{text}</bdi>
        </TxFact>
    )
}

interface TxNoteProps {
    txid: TxId
    note: string | null
}

function TxNote({ txid, note }: TxNoteProps) {
    const [draft, setDraft] = useState<string | null>(null)
    const save = useIpcMutation<null, string | null>({
        mutationFn: (next) => ipc.setTxNote(txid, next),
        errorTitle: "Could not save the note",
        invalidates: [txKeys.root],
    })
    const shownNote = save.isPending ? save.variables : note

    function commit(text: string): void {
        setDraft(null)
        const next = trimmedOrNull(text)
        if (next !== note) {
            save.mutate(next)
        }
    }

    if (draft !== null) {
        return (
            <TxFact label="Note">
                <Input
                    autoFocus
                    size="sm"
                    autoComplete="off"
                    value={draft}
                    onChange={(e) => {
                        setDraft(e.target.value)
                    }}
                    onBlur={() => {
                        commit(draft)
                    }}
                    onKeyDown={(e) => {
                        if (e.key === "Enter") {
                            e.currentTarget.blur()
                        }
                    }}
                />
            </TxFact>
        )
    }
    return (
        <TxFact label="Note">
            {shownNote === null ? null : (
                <span className="min-w-0 wrap-anywhere whitespace-pre-wrap select-text">
                    {shownNote}
                </span>
            )}
            <Button
                variant="ghost"
                size={shownNote === null ? "xs" : "icon-xs"}
                onClick={() => {
                    setDraft(shownNote ?? "")
                }}
            >
                <Icon name="rename" />
                {shownNote === null ? "Add a note" : null}
            </Button>
        </TxFact>
    )
}

interface ResendDialogProps extends DialogStateProps {
    txid: TxId
}

function ResendDialog({ txid, ...dialog }: ResendDialogProps) {
    const resend = useIpcMutation<null>({
        mutationFn: () => ipc.resendTx(txid),
        errorTitle: null,
        invalidates: [txKeys.root],
        shouldRefreshOnError: true,
        successToast: "The payment was sent again",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })
    return (
        <FormDialog
            {...dialog}
            size="sm"
            title="Send the payment again"
            description="If you have paid this another way since, sending it again pays twice."
            submitLabel="Send again"
            isBusy={resend.isPending}
            failure={
                resend.error === null
                    ? null
                    : {
                          title: "Could not send the payment again",
                          message: describeResendFailure(resend.error, txid.chain),
                      }
            }
            onSubmit={() => {
                resend.mutate()
            }}
        >
            <p className="text-body text-fg-muted">
                Jelly offers the same signed payment to the network once more. It asks several
                servers, which can take over a minute.
            </p>
        </FormDialog>
    )
}

interface TxKeyDialogProps extends DialogStateProps {
    txid: TxId
    counterparty: string | null
}

function TxKeyDialog({ txid, counterparty, ...dialog }: TxKeyDialogProps) {
    const items: DetailRow[] = [{ label: "Transaction ID", value: txid.value, copy: txid.value }]
    if (counterparty !== null) {
        items.push({ label: "Address you paid", value: counterparty, copy: counterparty })
    }
    return (
        <SecretRevealDialog
            {...dialog}
            title="Export transaction key"
            description="Give this only to the person you paid, or to someone who settles a dispute about this payment."
            warningHeading="This proves one payment"
            warning="With the transaction ID and the address you paid, this key proves how much you sent there. It says nothing about your other payments and cannot spend. Someone who also knows your main address may see the change."
            details={
                <>
                    <DetailList items={items} />
                    <p className="text-caption text-fg-muted">
                        The recipient needs all three to check the payment. A website that checks it
                        learns the amount and the address. Your seed phrase does not restore this
                        key.
                    </p>
                </>
            }
            fetchSecret={(password) => ipc.exportTxKey(txid, password)}
        />
    )
}

function statusText(row: TxEntry, chain: ChainId): string {
    if (row.isUnseen) {
        return UNSEEN_LABEL
    }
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
    isSuperseded: boolean
    isCancellable: boolean
    onBumpFee: () => void
    onCancel: () => void
    onShowOther: () => void
}

export function TxFacts({
    row,
    ownRows,
    isSuperseded,
    isCancellable,
    onBumpFee,
    onCancel,
    onShowOther,
}: TxFactsProps) {
    const resendDialog = useDialogPayload<TxId>()
    const contactDialog = useDialogPayload<Payee>()
    const keyDialog = useDialogPayload<TxId>()
    const chain = assetChain(row.asset)
    const txid: TxId = { chain, value: row.txid }
    const { hasDestinationTags, hasComments } = chainMeta(chain)
    const isPlaceholder = isBalanceChange(row)
    const canResend = row.canResend && !isSuperseded
    const canExportKey =
        chain === "monero" && row.direction === "outgoing" && row.outcome !== "failed"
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
    function nameOf(addresses: readonly string[]): string | null {
        return addresses.length === 1 && addresses[0] === row.counterparty
            ? partyName(row.party)
            : null
    }
    const newPayee: Payee | null =
        row.direction === "outgoing" &&
        row.call === null &&
        row.counterparty !== null &&
        row.party === null
            ? { address: row.counterparty, reference: trimmedOrNull(row.reference ?? "") }
            : null
    const contract = assetContract(row.asset)
    const explorer = explorerTxUrl(chain, row.txid)
    const canBump = canBumpFee(row) && !isSuperseded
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
            <TxCopyFact label="From" values={fromAddresses} name={nameOf(fromAddresses)} />
            <TxCopyFact label="To" values={toAddresses} name={nameOf(toAddresses)} />
            {row.reference !== null && (hasDestinationTags || hasComments) ? (
                <TxTextFact
                    label={hasDestinationTags ? "Destination tag" : "Comment"}
                    text={row.reference === "" ? "None" : row.reference}
                />
            ) : null}
            <TxFact label={isPlaceholder ? "Seen" : "Time"}>{time}</TxFact>
            {isPlaceholder ? null : (
                <>
                    <TxFact label="Status">
                        <span className="flex items-baseline gap-1.5">
                            {hasNotRun(row) ? null : <ConfirmationMark row={row} />}
                            {statusText(row, chain)}
                        </span>
                    </TxFact>
                    {row.confirmations > 0 ? (
                        <TxFact label="Confirmations">{confirmationsText(row, chain)}</TxFact>
                    ) : null}
                    {row.height === null ? null : (
                        <TxFact label="Block">{String(row.height)}</TxFact>
                    )}
                </>
            )}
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
                                isSigned={fiat.isSigned}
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
                                isSigned={fiat.isSigned}
                            />
                        )}
                    </TxFact>
                </>
            )}
            {row.detection === "balance_delta" ? (
                <TxFact label="Detail">
                    Jelly saw only that the balance changed. This can add up several payments.
                </TxFact>
            ) : null}
            {row.isUnseen ? (
                <TxFact label="Detail">
                    No server has shown this payment for a while. It may never have been sent, or it
                    may still go through. Its coins stay reserved.
                </TxFact>
            ) : null}
            {isTakenBack(row) ? (
                <TxFact label="Detail">
                    The sender replaced this payment, or it expired before it was confirmed.
                </TxFact>
            ) : null}

            {isPlaceholder ? null : <TxNote key={row.txid} txid={txid} note={row.note} />}

            <div className="flex flex-wrap gap-2 pt-1 empty:hidden">
                {explorer === null ? null : (
                    <ExplorerActions url={explorer} onOpen={() => ipc.openTxExplorer(txid)} />
                )}
                {canResend ? (
                    <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => {
                            resendDialog.show(txid)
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
                {row.replacedTxid !== null || isSuperseded ? (
                    <Button size="sm" variant="secondary" onClick={onShowOther}>
                        <Icon name={isSuperseded ? "back" : "next"} />
                        {isSuperseded ? "Show the replacement" : "Show the original"}
                    </Button>
                ) : null}
                {newPayee === null ? null : (
                    <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => {
                            contactDialog.show(newPayee)
                        }}
                    >
                        <Icon name="contacts" />
                        Save contact...
                    </Button>
                )}
                {canExportKey ? (
                    <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => {
                            keyDialog.show(txid)
                        }}
                    >
                        <Icon name="key" />
                        Transaction key...
                    </Button>
                ) : null}
            </div>

            {resendDialog.payload === null ? null : (
                <ResendDialog
                    key={resendDialog.key}
                    {...resendDialog.props}
                    txid={resendDialog.payload}
                />
            )}
            {contactDialog.payload === null ? null : (
                <ContactDialog
                    key={contactDialog.key}
                    {...contactDialog.props}
                    contact={null}
                    chains={[chain]}
                    defaults={{ chain, ...contactDialog.payload }}
                />
            )}
            {keyDialog.payload === null ? null : (
                <TxKeyDialog
                    key={keyDialog.key}
                    {...keyDialog.props}
                    txid={keyDialog.payload}
                    counterparty={row.counterparty}
                />
            )}
        </div>
    )
}
