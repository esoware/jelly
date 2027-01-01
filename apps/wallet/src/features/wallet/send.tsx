import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useDeferredValue, useMemo, useState } from "react"

import type { Payee } from "@/features/wallet/contacts.tsx"
import { NORMAL_FEE, withEstimatedGas } from "@/features/wallet/fee-form.ts"
import { FeeSection, quoteOf, useFeeQuote } from "@/features/wallet/fee.tsx"
import {
    AccountDeletionField,
    AdvancedFields,
    AmountField,
    CommentField,
    DestinationTagField,
    RecipientField,
    SourceFields,
} from "@/features/wallet/send-fields.tsx"
import { ReviewStep } from "@/features/wallet/send-review.tsx"
import { buildTxRequest, useSend } from "@/features/wallet/send-state.ts"
import type { SendFormErrors } from "@/features/wallet/send-state.ts"
import type {
    Amount,
    AmountEntry,
    AssetId,
    ChainId,
    FeeSelection,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { ZERO_AMOUNT, addAmounts, formatAmount, toBaseUnits } from "@/lib/amount.ts"
import { assetContract, assetDecimals, assetLabel, isSameAsset } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { fiatToBaseUnits } from "@/lib/fiat.ts"
import { trimmedOrNull } from "@/lib/format.ts"
import { addressBalance, groupBalances, spendableAmount } from "@/lib/portfolio.ts"
import { addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { settingQueries, useSettingMutation } from "@/query/setting.ts"
import { useVisibleAssets } from "@/query/token.ts"
import type { QuoteTarget } from "@/query/tx.ts"
import { useFiatCurrency, usePrice } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import {
    Dialog,
    DialogBody,
    DialogFooter,
    DialogFooterNote,
    DialogForm,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    DialogTransition,
} from "@/ui/dialog.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"

interface SendContentProps {
    chain: ChainId
    defaultAsset: AssetId
    onSent: () => void
}

function SendContent({ chain, defaultAsset, onSent }: SendContentProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const balances = useQuery(moneyQueries.balances())
    const settings = useSuspenseQuery(settingQueries.all())

    const canChooseEntry = settings.data.isPriceFeedEnabled
    const entry: AmountEntry = canChooseEntry ? settings.data.amountEntry : "units"

    const [chosenFromIds, setChosenFromIds] = useState<readonly number[] | null>(null)
    const [chosenAsset, setChosenAsset] = useState<AssetId | null>(null)
    const [to, setTo] = useState("")
    const [reference, setReference] = useState("")
    const [expiresAtUnixSecs, setExpiresAtUnixSecs] = useState<number | null>(null)
    const [amountInput, setAmountInput] = useState({ entry, text: "" })
    const [shouldSendMax, setShouldSendMax] = useState(false)
    const [shouldDeleteAccount, setShouldDeleteAccount] = useState(false)
    const [nonce, setNonce] = useState("")
    const [data, setData] = useState("")
    const [fee, setFee] = useState<FeeSelection>(NORMAL_FEE)
    const [shouldShowErrors, setShouldShowErrors] = useState(false)

    const saveEntry = useSettingMutation<AmountEntry>({
        mutationFn: ipc.setAmountEntry,
        patch: (amountEntry) => ({ amountEntry }),
        errorTitle: "Could not change how amounts are entered",
    })

    const asset = chosenAsset ?? defaultAsset
    const decimals = assetDecimals(asset)
    const price = usePrice(asset)
    const currency = useFiatCurrency()

    const parsedAmount =
        amountInput.entry === "fiat"
            ? fiatToBaseUnits(amountInput.text, currency, decimals, price)
            : toBaseUnits(amountInput.text, decimals)

    const sourceAddresses = addresses.data ?? []
    const sources = useMemo(() => {
        const rows = addresses.data ?? []
        return chosenFromIds === null
            ? rows.slice(0, 1)
            : chosenFromIds.flatMap((id) => rows.find((row) => row.id === id) ?? [])
    }, [addresses.data, chosenFromIds])

    const addressBalances = useMemo(() => groupBalances(balances.data ?? []), [balances.data])
    function balanceFor(addressId: number, wanted: AssetId): bigint | null {
        const balance = addressBalance(addressBalances, addressId, wanted)
        return balance === undefined ? null : spendableAmount(balance)
    }

    if (chosenFromIds === null) {
        const holder = sourceAddresses.find(
            (row) => (balanceFor(row.id, asset) ?? ZERO_AMOUNT) > ZERO_AMOUNT,
        )
        if (holder !== undefined) {
            setChosenFromIds([holder.id])
        }
    }

    function totalFor(wanted: AssetId): bigint | null {
        let total: bigint | null = ZERO_AMOUNT
        for (const row of sources) {
            total = addAmounts(total, balanceFor(row.id, wanted))
        }
        return total
    }

    const trimmedTo = to.trim()
    const deferredTo = useDeferredValue(trimmedTo)
    const validation = useQuery(addressQueries.validate(chain, deferredTo))
    const checked = deferredTo === trimmedTo ? validation.data : undefined
    const assets = useVisibleAssets(chain)

    function setTypedUnits(value: Amount, wanted: AssetId): void {
        const text = formatAmount(value, assetDecimals(wanted), { shouldGroup: false })
        setAmountInput({ entry: "units", text })
    }

    function changeRecipient(payee: Payee): void {
        setTo(payee.address)
        setReference(payee.reference ?? "")
        setExpiresAtUnixSecs(null)
        setFee(withEstimatedGas(fee))
    }

    function changeAsset(next: AssetId): void {
        setChosenAsset(next)
        setChosenFromIds(null)
        setNonce("")
        setAmountInput({ entry, text: "" })
        setShouldSendMax(shouldDeleteAccount)
        setFee(withEstimatedGas(fee))
    }

    let recipientError = validation.isError ? describeFailure(validation.error) : null
    const isLink =
        checked !== undefined &&
        (checked.asset ??
            checked.amount ??
            checked.destinationTag ??
            checked.comment ??
            checked.expiresAtUnixSecs) !== null
    if (isLink) {
        const contract = checked.asset?.kind === "token" ? checked.asset.contract : null
        const linkedAsset =
            checked.asset === null
                ? asset
                : assets.find((option) => assetContract(option) === contract)
        if (linkedAsset === undefined) {
            recipientError =
                "This link asks for a token you do not show. Add it under Manage tokens first."
        } else {
            if (!isSameAsset(linkedAsset, asset)) {
                changeAsset(linkedAsset)
            }
            changeRecipient({
                address: checked.address,
                reference: checked.destinationTag?.toString() ?? checked.comment,
            })
            setExpiresAtUnixSecs(checked.expiresAtUnixSecs)
            if (checked.amount !== null && !shouldDeleteAccount) {
                setTypedUnits(checked.amount, linkedAsset)
                setShouldSendMax(false)
            }
        }
    }

    function requestFor(recipient: string, requestFee: FeeSelection) {
        return buildTxRequest(
            {
                sources,
                asset,
                to: recipient,
                amount: parsedAmount,
                shouldSendMax,
                shouldDeleteAccount,
                reference,
                expiresAtUnixSecs,
                nonce,
                data,
            },
            requestFee,
        )
    }

    const quoteBuilt = validation.data === undefined ? null : requestFor(deferredTo, NORMAL_FEE)
    const quoteTarget: QuoteTarget = {
        kind: "send",
        request: quoteBuilt?.isOk === true ? quoteBuilt.request : null,
    }
    const flow = useSend<TxRequest>({
        prepare: ipc.prepareTx,
        prepareErrorTitle: "Could not build the transaction",
        onSubmitted: onSent,
    })

    const feeQuote = useFeeQuote(quoteTarget, fee, !flow.isReviewing)
    const sendBuilt = requestFor(trimmedTo, fee)
    const formErrors: SendFormErrors = shouldShowErrors && !sendBuilt.isOk ? sendBuilt.errors : {}

    const isReady = addresses.isSuccess && sourceAddresses.length > 0

    return (
        <DialogTransition step={flow.isReviewing ? 1 : 0} isLocked={flow.isSubmitting}>
            {flow.isReviewing ? (
                <ReviewStep flow={flow} />
            ) : (
                <DialogForm
                    onSubmit={() => {
                        if (isReady && !flow.isBusy) {
                            setShouldShowErrors(!sendBuilt.isOk)
                            if (sendBuilt.isOk) {
                                flow.start(sendBuilt.request)
                            }
                        }
                    }}
                >
                    <DialogHeader>
                        <DialogTitle>{`Send ${assetLabel(asset)}`}</DialogTitle>
                    </DialogHeader>
                    <DialogBody>
                        <ListStatus
                            state={addresses}
                            isEmpty={sourceAddresses.length === 0}
                            isCompact
                            errorTitle="Could not load your addresses"
                            emptyTitle="No address to send from"
                            emptyDescription="Add an address in the addresses panel first."
                            skeletonRowCount={3}
                            skeletonClassName="h-control-md"
                        >
                            <SourceFields
                                chain={chain}
                                addresses={sourceAddresses}
                                sources={sources}
                                fromError={formErrors.from}
                                onSourcesChange={(next) => {
                                    setChosenFromIds(next)
                                    setNonce("")
                                    setFee(withEstimatedGas(fee))
                                }}
                                assets={assets}
                                asset={asset}
                                onAssetChange={changeAsset}
                                balanceFor={balanceFor}
                                totalFor={totalFor}
                            />

                            <RecipientField
                                chain={chain}
                                value={to}
                                payee={
                                    checked === undefined
                                        ? null
                                        : {
                                              address: checked.address,
                                              reference: trimmedOrNull(reference),
                                          }
                                }
                                ownAddresses={sourceAddresses.filter(
                                    (row) => sources.length > 1 || !sources.includes(row),
                                )}
                                onPayeeChange={changeRecipient}
                                error={recipientError ?? formErrors.to}
                            />

                            <DestinationTagField
                                chain={chain}
                                value={reference}
                                error={formErrors.destinationTag}
                                onValueChange={setReference}
                            />

                            <AccountDeletionField
                                chain={chain}
                                shouldDelete={shouldDeleteAccount}
                                onShouldDeleteChange={(shouldDelete) => {
                                    setShouldDeleteAccount(shouldDelete)
                                    setShouldSendMax(shouldDelete)
                                    setAmountInput({ entry, text: "" })
                                }}
                            />

                            <CommentField
                                chain={chain}
                                value={reference}
                                onValueChange={setReference}
                            />

                            <AmountField
                                asset={asset}
                                entry={entry}
                                canChooseEntry={canChooseEntry}
                                onEntryChange={(next) => {
                                    if (next === "units" && parsedAmount.isOk) {
                                        setTypedUnits(parsedAmount.value, asset)
                                    } else if (price === null || !parsedAmount.isOk) {
                                        setAmountInput({ entry: next, text: "" })
                                    }
                                    saveEntry.mutate(next)
                                }}
                                input={amountInput}
                                parsedAmount={parsedAmount}
                                onAmountChange={(next) => {
                                    setAmountInput({ entry, text: next })
                                    setShouldSendMax(false)
                                }}
                                shouldSendMax={shouldSendMax}
                                maxAmount={
                                    feeQuote.isCurrent
                                        ? (quoteOf(feeQuote)?.maxAmount ?? null)
                                        : null
                                }
                                onSendMax={() => {
                                    setShouldSendMax(true)
                                }}
                                isLocked={shouldDeleteAccount}
                                balance={totalFor(asset)}
                                isUnderfunded={
                                    asset.kind === "native" &&
                                    feeQuote.estimate.status === "failed" &&
                                    feeQuote.estimate.isUnderfunded
                                }
                                error={formErrors.amount}
                            />

                            <AdvancedFields
                                asset={asset}
                                nonce={nonce}
                                data={data}
                                nonceError={formErrors.nonce}
                                dataError={formErrors.data}
                                onNonceChange={setNonce}
                                onDataChange={(next) => {
                                    setData(next)
                                    setFee(withEstimatedGas(fee))
                                }}
                            />

                            <FeeSection
                                chain={chain}
                                target={quoteTarget}
                                fee={fee}
                                quote={feeQuote}
                                onFeeChange={setFee}
                            />
                        </ListStatus>
                    </DialogBody>
                    <DialogFooter>
                        {flow.error === null ? null : (
                            <DialogFooterNote tone="danger">{flow.error}</DialogFooterNote>
                        )}
                        <Button type="submit" isLoading={flow.isBusy} disabled={!isReady}>
                            Review
                        </Button>
                    </DialogFooter>
                </DialogForm>
            )}
        </DialogTransition>
    )
}

interface SendDialogProps {
    chain: ChainId
    asset: AssetId
    open: boolean
    onOpenChange: (open: boolean) => void
}

export function SendDialog({ chain, asset, open, onOpenChange }: SendDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange} disablePointerDismissal>
            <DialogPopup>
                <SendContent
                    chain={chain}
                    defaultAsset={asset}
                    onSent={() => {
                        onOpenChange(false)
                    }}
                />
            </DialogPopup>
        </Dialog>
    )
}
