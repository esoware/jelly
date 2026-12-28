import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useDeferredValue, useState } from "react"

import { CreateAddressButton } from "@/features/wallet/address-dialogs.tsx"
import { NORMAL_FEE, withEstimatedGas } from "@/features/wallet/fee-form.ts"
import {
    FeeSection,
    QUOTE_DELAY_MS,
    isUnderfunded,
    quoteOf,
    useFeeQuote,
} from "@/features/wallet/fee.tsx"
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
import {
    buildTxRequest,
    displayableInput,
    emptyAmount,
    parseAmountInput,
    useSend,
    withEntry,
} from "@/features/wallet/send-state.ts"
import type { AmountInput, SendFormErrors } from "@/features/wallet/send-state.ts"
import type {
    Amount,
    AmountEntry,
    AssetId,
    ChainId,
    FeeSelection,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { ZERO_AMOUNT, addAmounts } from "@/lib/amount.ts"
import { assetLabel, chainMeta } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { addressBalance, holdsAsset } from "@/lib/portfolio.ts"
import { addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { settingQueries, useSettingMutation } from "@/query/setting.ts"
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
import { useSettled } from "@/ui/use-settled.ts"
import { ListStatus } from "@/widgets/list-status.tsx"

function useQuotedText(text: string): string {
    const settled = useSettled(text, QUOTE_DELAY_MS)
    return text === "" ? text : settled
}

function useQuotedInput(input: AmountInput): AmountInput {
    const settled = useSettled(input, QUOTE_DELAY_MS)
    return input.kind === "max" || input.text === "" ? input : settled
}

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
    const [destinationTag, setDestinationTag] = useState("")
    const [comment, setComment] = useState("")
    const [amountInput, setAmountInput] = useState<AmountInput>(() => emptyAmount(entry))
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
    const price = usePrice(asset)
    const currency = useFiatCurrency()

    const sourceAddresses = addresses.data ?? []
    const balanceRows = balances.data ?? []

    function sourceIdsFor(wanted: AssetId): number[] {
        const holder =
            sourceAddresses.find((row) => holdsAsset(balanceRows, row.id, wanted)) ??
            sourceAddresses.at(0)
        return holder === undefined ? [] : [holder.id]
    }

    if (chosenFromIds === null && sourceAddresses.length > 0 && !balances.isPending) {
        setChosenFromIds(sourceIdsFor(asset))
    }
    const fromIds = chosenFromIds ?? sourceIdsFor(asset)
    const sources = fromIds.flatMap((id) => sourceAddresses.filter((row) => row.id === id))

    function balanceFor(addressId: number, wanted: AssetId): Amount | null {
        return addressBalance(balanceRows, addressId, wanted)?.amount ?? null
    }

    function totalFor(wanted: AssetId): bigint | null {
        let total: bigint | null = ZERO_AMOUNT
        for (const row of sources) {
            total = addAmounts(total, balanceFor(row.id, wanted))
        }
        return total
    }

    const displayedInput = displayableInput(amountInput, entry, price)
    const parsedAmount = parseAmountInput(displayedInput, asset, currency, price)

    const quotedInput = useQuotedInput(amountInput)
    const quotedTag = useQuotedText(destinationTag)
    const quotedComment = useQuotedText(comment)
    const quotedNonce = useQuotedText(nonce)
    const quotedData = useQuotedText(data)
    const isQuoteSettled =
        quotedInput === amountInput &&
        quotedTag === destinationTag &&
        quotedComment === comment &&
        quotedNonce === nonce &&
        quotedData === data

    const trimmedTo = to.trim()
    const deferredTo = useDeferredValue(trimmedTo)
    const validation = useQuery(addressQueries.validate(chain, deferredTo))
    const canonicalTo = validation.data?.address ?? null
    const recipientError = validation.isError ? describeFailure(validation.error) : null
    const isRecipientChecked = canonicalTo !== null && deferredTo === trimmedTo

    const quoteBuilt =
        canonicalTo === null
            ? null
            : buildTxRequest(
                  {
                      sources,
                      asset,
                      to: deferredTo,
                      amount: parseAmountInput(
                          displayableInput(quotedInput, entry, price),
                          asset,
                          currency,
                          price,
                      ),
                      shouldDeleteAccount,
                      destinationTag: quotedTag,
                      comment: quotedComment,
                      nonce: quotedNonce,
                      data: quotedData,
                  },
                  NORMAL_FEE,
              )
    const quoteTarget: QuoteTarget = {
        kind: "send",
        request: quoteBuilt?.isOk === true ? quoteBuilt.request : null,
    }
    const settledQuote = useFeeQuote(quoteTarget, fee)
    const feeQuote = isQuoteSettled
        ? settledQuote
        : { ...settledQuote, isCurrent: false, isFetching: canonicalTo !== null }
    const sendBuilt = buildTxRequest(
        {
            sources,
            asset,
            to: trimmedTo,
            amount: parsedAmount,
            shouldDeleteAccount,
            destinationTag,
            comment,
            nonce,
            data,
        },
        fee,
    )
    const formErrors: SendFormErrors = shouldShowErrors && !sendBuilt.isOk ? sendBuilt.errors : {}

    const flow = useSend<TxRequest>({
        prepare: ipc.prepareTx,
        prepareErrorTitle: "Could not build the transaction",
        onSubmitted: onSent,
    })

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
                            emptyDescription="Create an address and receive to it first."
                            emptyAction={<CreateAddressButton chain={chain} />}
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
                                asset={asset}
                                onAssetChange={(next) => {
                                    setChosenAsset(next)
                                    if (!fromIds.some((id) => holdsAsset(balanceRows, id, next))) {
                                        setChosenFromIds(sourceIdsFor(next))
                                        setNonce("")
                                    }
                                    setAmountInput(emptyAmount(entry))
                                    setData("")
                                    setFee(withEstimatedGas(fee))
                                }}
                                balanceFor={balanceFor}
                                totalFor={totalFor}
                            />

                            <RecipientField
                                chain={chain}
                                value={to}
                                onValueChange={(next) => {
                                    setTo(next)
                                    setDestinationTag("")
                                    setComment("")
                                    setFee(withEstimatedGas(fee))
                                }}
                                onContactPick={(contact) => {
                                    const reference = contact.reference ?? ""
                                    setTo(contact.address)
                                    setDestinationTag(
                                        chainMeta(chain).hasDestinationTags ? reference : "",
                                    )
                                    setComment(chainMeta(chain).hasComments ? reference : "")
                                    setFee(withEstimatedGas(fee))
                                }}
                                isChecked={isRecipientChecked}
                                error={recipientError ?? formErrors.to}
                            />

                            <DestinationTagField
                                chain={chain}
                                value={destinationTag}
                                error={formErrors.destinationTag}
                                onValueChange={setDestinationTag}
                            />

                            <AccountDeletionField
                                chain={chain}
                                shouldDelete={shouldDeleteAccount}
                                onShouldDeleteChange={(shouldDelete) => {
                                    setShouldDeleteAccount(shouldDelete)
                                    setAmountInput(
                                        shouldDelete ? { kind: "max" } : emptyAmount(entry),
                                    )
                                }}
                            />

                            <CommentField
                                chain={chain}
                                value={comment}
                                onValueChange={setComment}
                            />

                            <AmountField
                                asset={asset}
                                entry={entry}
                                canChooseEntry={canChooseEntry}
                                onEntryChange={(next) => {
                                    setAmountInput(
                                        withEntry(displayedInput, parsedAmount, asset, next),
                                    )
                                    saveEntry.mutate(next)
                                }}
                                input={displayedInput}
                                parsedAmount={parsedAmount}
                                onAmountChange={(text) => {
                                    setAmountInput({ kind: "typed", entry, text })
                                }}
                                maxAmount={
                                    feeQuote.isCurrent
                                        ? (quoteOf(feeQuote)?.maxAmount ?? null)
                                        : null
                                }
                                onSendMax={() => {
                                    setAmountInput({ kind: "max" })
                                }}
                                isLocked={shouldDeleteAccount}
                                balance={totalFor(asset)}
                                isFeeUncovered={asset.kind === "native" && isUnderfunded(feeQuote)}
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
        <Dialog open={open} onOpenChange={onOpenChange} canCloseOnOutsideClick={false}>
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
