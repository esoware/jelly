import { useEffect, useReducer, useRef } from "react"

import type {
    AddressRecord,
    Amount,
    AmountEntry,
    AssetId,
    FeeSelection,
    FiatCurrency,
    PendingTxId,
    PreparedTx,
    SendAmount,
    TxId,
    TxPreview,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { IpcError, attemptAndWait, hasCode, ipc } from "@/ipc/client.ts"
import { formatAmount, isZeroAmount, toBaseUnits } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    canAssetCarryData,
    chainMeta,
    isSameAsset,
} from "@/lib/chain.ts"
import { UNRESOLVED_MESSAGE, UNRESOLVED_TITLE, describeFailure } from "@/lib/failure.ts"
import { fiatToBaseUnits } from "@/lib/fiat.ts"
import { MAX_U32, WHOLE_NUMBER, parseOptionalWhole } from "@/lib/format.ts"
import type { Parsed } from "@/lib/format.ts"
import { moneyKeys } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import { notify } from "@/ui/toast.tsx"

export type AmountInput = { kind: "max" } | { kind: "typed"; entry: AmountEntry; text: string }

export function emptyAmount(entry: AmountEntry): AmountInput {
    return { kind: "typed", entry, text: "" }
}

export function displayableInput(
    input: AmountInput,
    entry: AmountEntry,
    price: bigint | null,
): AmountInput {
    if (input.kind === "max" || input.entry === entry) {
        return input
    }
    return entry === "fiat" && price !== null ? input : emptyAmount(entry)
}

export function parseAmountInput(
    input: AmountInput,
    asset: AssetId,
    currency: FiatCurrency,
    price: bigint | null,
): Parsed<SendAmount> {
    if (input.kind === "max") {
        return { isOk: true, value: input }
    }
    const decimals = assetDecimals(asset)
    const parsed: Parsed<Amount> =
        input.entry === "fiat"
            ? fiatToBaseUnits(input.text, currency, decimals, price)
            : toBaseUnits(input.text, decimals)
    return parsed.isOk ? { isOk: true, value: { kind: "exact", value: parsed.value } } : parsed
}

export function withEntry(
    input: AmountInput,
    parsed: Parsed<SendAmount>,
    asset: AssetId,
    entry: AmountEntry,
): AmountInput {
    if (input.kind === "max" || input.entry === entry) {
        return input
    }
    if (!parsed.isOk || parsed.value.kind === "max") {
        return emptyAmount(entry)
    }
    if (entry === "fiat") {
        return input
    }
    const text = formatAmount(parsed.value.value, assetDecimals(asset), { shouldGroup: false })
    return { kind: "typed", entry, text }
}

const HEX_BODY = /^[0-9a-fA-F]*$/u

interface SendFormValues {
    sources: readonly AddressRecord[]
    asset: AssetId
    to: string
    amount: Parsed<SendAmount>
    shouldDeleteAccount: boolean
    destinationTag: string
    comment: string
    expiresAtUnixSecs: number | null
    nonce: string
    data: string
}

type SendFieldKey = "from" | "to" | "amount" | "destinationTag" | "nonce" | "data"

export type SendFormErrors = Partial<Record<SendFieldKey, string>>

type SendRequestResult =
    | { isOk: true; request: TxRequest }
    | { isOk: false; errors: SendFormErrors }

function parseData(raw: string): Parsed<string | null> {
    const text = raw.trim()
    const body = text.startsWith("0x") || text.startsWith("0X") ? text.slice(2) : text
    if (!HEX_BODY.test(body) || body.length % 2 !== 0) {
        return { isOk: false, error: "Enter the data as an even number of hex digits." }
    }
    return { isOk: true, value: body === "" ? null : `0x${body.toLowerCase()}` }
}

export function buildTxRequest(values: SendFormValues, fee: FeeSelection): SendRequestResult {
    const errors: SendFormErrors = {}
    const { sources } = values
    const chainFacts = chainMeta(assetChain(values.asset))
    const to = values.to.trim()

    if (sources.length === 0) {
        errors.from = "Choose a source address."
    }
    if (to === "") {
        errors.to = "Enter a recipient address."
    }

    const data = parseData(canAssetCarryData(values.asset) ? values.data : "")
    if (!data.isOk) {
        errors.data = data.error
    }
    const canBeZero = !data.isOk || data.value !== null

    let amount: SendAmount = { kind: "max" }
    if (!values.shouldDeleteAccount) {
        const parsed = values.amount
        if (!parsed.isOk) {
            errors.amount = parsed.error
        } else if (
            parsed.value.kind === "exact" &&
            isZeroAmount(parsed.value.value) &&
            !canBeZero
        ) {
            errors.amount = "Enter an amount above zero."
        } else {
            amount = parsed.value
        }
    }

    let destinationTag: number | null = null
    const tag = values.destinationTag.trim()
    if (tag !== "") {
        if (!WHOLE_NUMBER.test(tag) || Number(tag) > MAX_U32) {
            errors.destinationTag = `Enter a whole number from 0 to ${String(MAX_U32)}.`
        } else {
            destinationTag = Number(tag)
        }
    }

    const nonce = parseOptionalWhole(
        values.nonce,
        Number.MAX_SAFE_INTEGER,
        "Enter the nonce as a whole number.",
    )
    if (!nonce.isOk) {
        errors.nonce = nonce.error
    }

    if (!nonce.isOk || !data.isOk || Object.keys(errors).length > 0) {
        return { isOk: false, errors }
    }

    return {
        isOk: true,
        request: {
            fromAddressIds: sources.map((row) => row.id),
            destinationTag,
            comment: chainFacts.hasComments && values.comment !== "" ? values.comment : null,
            expiresAtUnixSecs: values.expiresAtUnixSecs,
            shouldDeleteAccount: values.shouldDeleteAccount,
            to,
            asset: values.asset,
            amount,
            fee,
            nonce: chainFacts.canPinNonce ? nonce.value : null,
            data: data.value,
        },
    }
}

type SendState =
    | { status: "idle" }
    | { status: "preparing" }
    | { status: "preview"; prepared: PreparedTx; hasChanged: boolean; passwordError: string | null }
    | { status: "submitting"; prepared: PreparedTx; approved: PreparedTx }
    | { status: "rebuilding"; approved: PreparedTx }
    | { status: "submitted"; prepared: PreparedTx }
    | { status: "unresolved"; txid: TxId | null }
    | { status: "error"; prepared: PreparedTx | null; message: string }

type SendAction =
    | { type: "reset" }
    | { type: "prepare" }
    | { type: "prepared"; prepared: PreparedTx }
    | { type: "confirm" }
    | { type: "expired" }
    | { type: "rebuilt"; prepared: PreparedTx; shouldResubmit: boolean }
    | { type: "submitted" }
    | { type: "unresolved"; txid: TxId | null }
    | { type: "password-rejected"; message: string }
    | { type: "failed"; message: string }

const IDLE_SEND: SendState = { status: "idle" }

export function preparedOf(state: SendState): PreparedTx | null {
    switch (state.status) {
        case "preview":
        case "submitting":
        case "submitted":
        case "error": {
            return state.prepared
        }
        case "idle":
        case "preparing":
        case "rebuilding":
        case "unresolved": {
            return null
        }
    }
}

function isSubmitting(state: SendState): boolean {
    return state.status === "submitting" || state.status === "rebuilding"
}

function discardableOf(state: SendState): PreparedTx | null {
    return state.status === "preview" || state.status === "error" ? state.prepared : null
}

function isStillApproved(approved: TxPreview, rebuilt: TxPreview): boolean {
    return (
        approved.chain === rebuilt.chain &&
        isSameAsset(approved.asset, rebuilt.asset) &&
        approved.from.length === rebuilt.from.length &&
        approved.from.every((address, i) => address === rebuilt.from.at(i)) &&
        approved.to === rebuilt.to &&
        approved.amount === rebuilt.amount &&
        BigInt(rebuilt.fee) <= BigInt(approved.fee) &&
        approved.rent === rebuilt.rent &&
        approved.destinationTag === rebuilt.destinationTag &&
        approved.comment === rebuilt.comment &&
        approved.warnings.length === rebuilt.warnings.length &&
        approved.warnings.every(({ kind, message }, i) => {
            const warning = rebuilt.warnings.at(i)
            return warning?.kind === kind && warning.message === message
        })
    )
}

function sendReducer(state: SendState, action: SendAction): SendState {
    switch (action.type) {
        case "reset": {
            return IDLE_SEND
        }

        case "prepare": {
            return { status: "preparing" }
        }

        case "prepared": {
            return {
                status: "preview",
                prepared: action.prepared,
                hasChanged: false,
                passwordError: null,
            }
        }

        case "confirm": {
            return state.status === "preview"
                ? {
                      status: "submitting",
                      prepared: state.prepared,
                      approved: state.prepared,
                  }
                : state
        }

        case "expired": {
            return state.status === "submitting"
                ? { status: "rebuilding", approved: state.approved }
                : state
        }

        case "rebuilt": {
            if (state.status !== "rebuilding") {
                return state
            }
            if (action.shouldResubmit) {
                return { status: "submitting", prepared: action.prepared, approved: state.approved }
            }
            return {
                status: "preview",
                prepared: action.prepared,
                hasChanged: true,
                passwordError: null,
            }
        }

        case "submitted": {
            return state.status === "submitting"
                ? { status: "submitted", prepared: state.prepared }
                : state
        }

        case "unresolved": {
            return { status: "unresolved", txid: action.txid }
        }

        case "password-rejected": {
            return state.status === "submitting"
                ? {
                      status: "preview",
                      prepared: state.prepared,
                      hasChanged: false,
                      passwordError: action.message,
                  }
                : state
        }

        case "failed": {
            return { status: "error", prepared: preparedOf(state), message: action.message }
        }
    }
}

let lastPreparation: Promise<void> = Promise.resolve()

const MAX_AUTO_REBUILDS = 2

const EXHAUSTED_ERROR =
    "The transaction kept expiring and automatic retries were exhausted. Nothing was sent. Review it and try again."

function unresolvedTxid(error: unknown): TxId | null {
    return error instanceof IpcError && error.detail?.kind === "unresolved"
        ? error.detail.txid
        : null
}

interface SubmitVariables<TIntent> {
    intent: TIntent
    prepared: PreparedTx
    password: string
}

function discardPending(pendingId: PendingTxId): Promise<void> {
    return attemptAndWait("Pending transaction release", () => ipc.deletePendingTx(pendingId))
}

function queueDiscard(pendingId: PendingTxId): void {
    const earlier = lastPreparation
    async function run(): Promise<void> {
        await earlier
        await discardPending(pendingId)
    }
    lastPreparation = run()
}

export interface SendController<TIntent> {
    state: SendState
    isBusy: boolean
    isSubmitting: boolean
    isReviewing: boolean
    error: string | null
    start: (intent: TIntent) => void
    reset: () => void
    confirm: (password: string) => void
}

interface UseSendOptions<TIntent> {
    prepare: (intent: TIntent) => Promise<PreparedTx>
    prepareErrorTitle: string
    onSubmitted: () => void
}

export function useSend<TIntent>(options: UseSendOptions<TIntent>): SendController<TIntent> {
    const [state, dispatch] = useReducer(sendReducer, IDLE_SEND)
    const intentRef = useRef<TIntent | null>(null)
    const discardableRef = useRef<PreparedTx | null>(null)
    const isUnresolvedRef = useRef(false)
    const generationRef = useRef(0)

    useEffect(() => {
        discardableRef.current = discardableOf(state)
        isUnresolvedRef.current = state.status === "unresolved"
    })

    useEffect(
        () => () => {
            generationRef.current += 1
            if (discardableRef.current !== null) {
                queueDiscard(discardableRef.current.id)
            }
            if (isUnresolvedRef.current) {
                notify.warning(UNRESOLVED_TITLE, UNRESOLVED_MESSAGE)
            }
        },
        [],
    )

    async function attemptSubmit(
        variables: SubmitVariables<TIntent>,
        prepared: PreparedTx,
        rebuildCount: number,
    ): Promise<TxId | null> {
        const startedGeneration = generationRef.current
        try {
            return await ipc.submitTx(prepared.id, variables.password)
        } catch (error) {
            if (hasCode(error, "unresolved") || hasCode(error, "panic")) {
                dispatch({ type: "unresolved", txid: unresolvedTxid(error) })
                if (startedGeneration !== generationRef.current) {
                    notify.warning(UNRESOLVED_TITLE, UNRESOLVED_MESSAGE)
                }
                return null
            }
            if (!hasCode(error, "rebuild_required")) {
                throw error
            }
            if (rebuildCount >= MAX_AUTO_REBUILDS) {
                dispatch({ type: "failed", message: EXHAUSTED_ERROR })
                return null
            }
            dispatch({ type: "expired" })
            const rebuilt = await options.prepare(variables.intent)
            const shouldResubmit = isStillApproved(variables.prepared.preview, rebuilt.preview)
            dispatch({ type: "rebuilt", prepared: rebuilt, shouldResubmit })
            if (!shouldResubmit) {
                notify.warning("The transaction changed", "Review it and confirm again.")
                return null
            }
            return attemptSubmit(variables, rebuilt, rebuildCount + 1)
        }
    }

    const submit = useIpcMutation<TxId | null, SubmitVariables<TIntent>>({
        mutationFn: (variables) => attemptSubmit(variables, variables.prepared, 0),
        errorTitle: (error) =>
            hasCode(error, "wrong_password") ? null : "Could not send the transaction",
        invalidates: [txKeys.root, txKeys.quotes, moneyKeys.root],
        onDone: (txid) => {
            if (txid !== null) {
                notify.success("The transaction was sent to the network")
                options.onSubmitted()
            }
        },
    })

    async function runPrepare(
        next: TIntent,
        startedGeneration: number,
        earlier: Promise<void>,
    ): Promise<void> {
        await earlier
        if (startedGeneration !== generationRef.current) {
            return
        }
        try {
            const prepared = await options.prepare(next)
            if (startedGeneration !== generationRef.current) {
                await discardPending(prepared.id)
                return
            }
            dispatch({ type: "prepared", prepared })
        } catch (error) {
            if (startedGeneration === generationRef.current) {
                const message = describeFailure(error)
                dispatch({ type: "failed", message })
                notify.failure(options.prepareErrorTitle, message)
            }
        }
    }

    async function runSubmit(variables: SubmitVariables<TIntent>): Promise<void> {
        try {
            const txid = await submit.mutateAsync(variables)
            if (txid !== null) {
                dispatch({ type: "submitted" })
            }
        } catch (error) {
            if (hasCode(error, "wrong_password")) {
                dispatch({ type: "password-rejected", message: describeFailure(error) })
                return
            }
            dispatch({ type: "failed", message: describeFailure(error) })
        }
    }

    function discardHeld(): void {
        const held = discardableOf(state)
        if (held !== null) {
            queueDiscard(held.id)
        }
    }

    function start(next: TIntent): void {
        discardHeld()
        intentRef.current = next
        generationRef.current += 1
        dispatch({ type: "prepare" })
        lastPreparation = runPrepare(next, generationRef.current, lastPreparation)
    }

    function reset(): void {
        if (isSubmitting(state)) {
            return
        }
        discardHeld()
        intentRef.current = null
        generationRef.current += 1
        dispatch({ type: "reset" })
    }

    function confirm(password: string): void {
        if (state.status !== "preview") {
            return
        }
        const currentIntent = intentRef.current
        if (currentIntent === null) {
            return
        }
        const { prepared } = state
        dispatch({ type: "confirm" })
        void runSubmit({ intent: currentIntent, prepared, password })
    }

    return {
        state,
        isBusy: state.status === "preparing" || isSubmitting(state),
        isSubmitting: isSubmitting(state),
        isReviewing:
            isSubmitting(state) ||
            state.status === "preview" ||
            state.status === "submitted" ||
            state.status === "unresolved",
        error: state.status === "error" ? state.message : null,
        start,
        reset,
        confirm,
    }
}
