import type {
    ChainId,
    EndpointAttempt,
    ErrorCode,
    FailureKind,
    IpcErrorDetail,
    RejectionKind,
    SkipReason,
    StaleChain,
} from "@/ipc/bindings.gen.ts"
import { IpcError } from "@/ipc/client.ts"
import { chainMeta, chainName, formatAssetAmount } from "@/lib/chain.ts"
import { formatTimestamp } from "@/lib/format.ts"

const MAX_LISTED_ATTEMPTS = 3

const INTERNAL_FAILURE = "Jelly encountered an internal error."

export const UNRESOLVED_TITLE = "Transaction status unknown"

export const UNRESOLVED_MESSAGE =
    "The transaction may still go through. Check Activity before you send it again."

const CODE_MESSAGES: Record<IpcError["code"], string> = {
    starting: "Jelly is still starting.",
    locked: "The wallet is locked.",
    wrong_password: "The password is incorrect.",
    wrong_passphrase: "The passphrase is incorrect.",
    passphrase_required: "Enter the wallet passphrase.",
    not_found: "That record no longer exists.",
    already_exists: "That already exists.",
    invalid_input: "Check the value and try again.",
    invalid_address: "Enter a valid address for this chain.",
    insufficient_funds: "The balance is too low for this transfer.",
    endpoints_down: "No endpoint responded. Check your endpoint settings.",
    rpc: "The chain returned an error.",
    no_adapter: "Jelly is not syncing this chain.",
    unsupported: "This chain does not support that operation.",
    confirmation_required: "The confirmation text did not match.",
    unknown_pending_tx: "This transaction is no longer ready to send. Review it again.",
    rebuild_required: "The transaction expired. Review it again before sending.",
    rejected: "The network refused the transaction.",
    unresolved: UNRESOLVED_MESSAGE,
    signing: "The transaction could not be signed.",
    protocol_too_new: "Update Jelly to use this endpoint's protocol.",
    address_mismatch: "The key does not match the saved address.",
    storage: "Jelly could not access its files.",
    keychain: "Jelly could not access the system keychain.",
    vault_missing: "The file with this wallet's keys is missing.",
    vault_unreadable: "The file with this wallet's keys is damaged.",
    vault_too_new:
        "A newer version of Jelly saved this wallet, and this version cannot read it. Its keys are unchanged. Update Jelly to open it.",
    master_key_missing:
        "The system keychain has no entry for this wallet, so no password opens it on this computer.",
    prices_unavailable: "Prices are unavailable right now.",
    token_search_unavailable: "Token search did not answer. Try again, or paste the contract.",
    panic: INTERNAL_FAILURE,
    internal: INTERNAL_FAILURE,
    transport: "Jelly could not reach the wallet engine.",
    unrecognized: INTERNAL_FAILURE,
}

const ATTEMPT_FAILURES: Record<FailureKind, string> = {
    connect: "could not be reached",
    tls: "could not establish a secure connection",
    key_changed: "has a new key",
    certificate_dates: "has a certificate that is not valid today",
    timeout: "timed out",
    transport: "dropped the connection",
    protocol: "returned an unreadable response",
    missing_data: "did not have the requested data",
    rate_limited: "received too many requests",
    unavailable: "was unavailable",
    server: "reported a server error",
    client: "refused the request",
}

const REJECTION_MESSAGES: Record<RejectionKind, string> = {
    already_known: "The network already has this transaction.",
    below_relay_fee: "The fee is below the network minimum.",
    below_incremental_relay_fee: "Increase the fee further to replace the earlier transaction.",
    missing_or_spent: "A required coin or account is missing or already spent.",
    insufficient_funds: "The balance cannot cover the payment and fee.",
    double_spend: "These funds have already been spent.",
    dust: "A transaction output is below the network minimum.",
    too_long_mempool_chain: "This transaction depends on too many unconfirmed transactions.",
    nonce_too_low: "That nonce has already been used.",
    nonce_too_high: "An earlier transaction from this account has not reached the network.",
    replacement_underpriced: "Increase the fee further to replace the earlier transaction.",
    gas_too_low: "The gas limit is too low for this transaction.",
    stale_reference: "The transaction refers to an expired block.",
    not_yet_final: "The server has not seen the newest block yet.",
    reverted: "The contract rejected this transaction.",
    unclassified: "The network refused the transaction.",
}

const SKIP_MESSAGES: Record<SkipReason, (name: string) => string> = {
    no_endpoints: (name) => `No ${name} endpoint is available. Check your endpoint settings.`,
    no_keys: (name) => `This wallet holds no key for ${name}.`,
    build_failed: (name) => `Jelly could not set up ${name}. Check your network settings.`,
    state_damaged: (name) =>
        `The ${name} data that Jelly saved for this wallet is damaged. To start over, save a restore height in Settings under Chains. Jelly then no longer follows payments that are on their way.`,
}

function describeAttempts(attempts: readonly EndpointAttempt[]): string {
    const listed = attempts
        .slice(0, MAX_LISTED_ATTEMPTS)
        .map((attempt) => `${attempt.endpoint} ${ATTEMPT_FAILURES[attempt.kind]}`)
        .join(", ")
    const unlistedCount = attempts.length - MAX_LISTED_ATTEMPTS
    return unlistedCount > 0 ? `${listed}, and ${String(unlistedCount)} more` : listed
}

function describeDetail(detail: IpcErrorDetail): string {
    switch (detail.kind) {
        case "insufficient_funds": {
            return `You need at least ${formatAssetAmount(detail.needed, detail.asset)}. You have ${formatAssetAmount(detail.available, detail.asset)}.`
        }
        case "endpoints_down": {
            if (detail.attempts.length === 0) {
                return `No ${chainName(detail.chain)} endpoint is available. Check your endpoint settings.`
            }
            return `Jelly could not reach ${chainName(detail.chain)}. Endpoint failures: ${describeAttempts(detail.attempts)}.`
        }
        case "rejected": {
            return `${REJECTION_MESSAGES[detail.rejection]} Nothing was sent.`
        }
        case "unresolved": {
            return UNRESOLVED_MESSAGE
        }
        case "no_adapter": {
            const name = chainName(detail.chain)
            return detail.reason === null
                ? `Jelly is not syncing ${name} for this wallet.`
                : SKIP_MESSAGES[detail.reason](name)
        }
        case "protocol_too_new": {
            return `This endpoint uses ${chainName(detail.chain)} protocol v${detail.version}. Update Jelly to use it.`
        }
        case "schema_too_new": {
            return `This database needs a newer version of Jelly. Its schema is v${String(detail.found)}. This version supports v${String(detail.supported)}.`
        }
    }
}

export function describeFailure(error: unknown): string {
    if (!(error instanceof IpcError)) {
        return INTERNAL_FAILURE
    }
    if (error.detail !== null) {
        return describeDetail(error.detail)
    }
    if (error.code === "invalid_input" && error.message.length > 0) {
        return error.message
    }
    return CODE_MESSAGES[error.code]
}

const LOW_FEE_REJECTIONS: ReadonlySet<RejectionKind> = new Set<RejectionKind>([
    "below_relay_fee",
    "below_incremental_relay_fee",
    "replacement_underpriced",
])

export function describeResendFailure(error: IpcError, chain: ChainId): string {
    if (error.detail?.kind === "rejected") {
        if (!LOW_FEE_REJECTIONS.has(error.detail.rejection)) {
            return "The network refused it. It is still pending."
        }
        const refusal = "The network refused it because its fee is too low. It is still pending."
        return chainMeta(chain).canCancel ? `${refusal} Bump its fee instead.` : refusal
    }
    return error.code === "endpoints_down"
        ? "No server answered. Try again."
        : describeFailure(error)
}

export function describeStaleChain({ chain, code, lastSyncedUnixSecs }: StaleChain): string {
    const name = chainName(chain)
    const reasons: Partial<Record<ErrorCode, string>> = {
        protocol_too_new: `${name} has moved to a version this Jelly does not know. Update Jelly to keep it in sync.`,
        no_adapter: SKIP_MESSAGES.state_damaged(name),
    }
    const reason = reasons[code] ?? CODE_MESSAGES[code]
    const lastSync =
        lastSyncedUnixSecs === null
            ? "It has not synced since you unlocked the wallet."
            : `It last synced on ${formatTimestamp(lastSyncedUnixSecs)}.`
    return `${reason} ${lastSync}`
}
