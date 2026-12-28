import { useQuery, useSuspenseQuery } from "@tanstack/react-query"
import { useDeferredValue, useState } from "react"
import type { RefObject } from "react"

import type { AddressRecord, ChainId, ContactRecord } from "@/ipc/bindings.gen.ts"
import { hasCode, ipc } from "@/ipc/client.ts"
import { allChains, chainMeta, chainName, unlabeledName } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { MAX_U32, firstGrapheme, parseOptionalWhole, trimmedOrNull } from "@/lib/format.ts"
import { addressQueries } from "@/query/address.ts"
import { chainQueries } from "@/query/chain.ts"
import { contactKeys, contactQueries } from "@/query/contact.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import { accentStyle } from "@/ui/accent-style.ts"
import { Button } from "@/ui/button.tsx"
import { FormDialog, useDialogPayload } from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { EmptyState } from "@/ui/empty-state.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Menu, MenuGroup, MenuItem, MenuPopup, MenuTrigger } from "@/ui/menu.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { Row, RowActions } from "@/ui/row.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { TooltipText } from "@/ui/tooltip.tsx"
import { useSettled } from "@/ui/use-settled.ts"
import { AddressOption } from "@/widgets/address.tsx"
import { CopyButton, DetailList } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import { CHAIN_BRANDS, ChainLogo } from "@/widgets/logos.tsx"
import { SearchInput } from "@/widgets/search-input.tsx"

const MAX_INITIALS = 2

interface ContactAvatarProps {
    name: string
    chain: ChainId
    size?: "md" | "sm" | undefined
}

function ContactAvatar({ name, chain, size = "md" }: ContactAvatarProps) {
    const initials = name
        .trim()
        .split(/\s+/u)
        .slice(0, MAX_INITIALS)
        .map((word) => firstGrapheme(word) ?? "")
        .join("")
        .toUpperCase()

    return (
        <span
            style={accentStyle(CHAIN_BRANDS[chain].color)}
            data-size={size}
            className="flex shrink-0 items-center justify-center rounded-full bg-accent-active text-caption font-semibold text-fg select-none data-[size=md]:size-8 data-[size=sm]:size-6"
        >
            {initials}
        </span>
    )
}

interface ContactPayeeProps {
    contact: ContactRecord
    hasTooltip?: boolean | undefined
}

function ContactPayee({ contact, hasTooltip = true }: ContactPayeeProps) {
    const { chain, address, reference } = contact
    const label = chainMeta(chain).hasDestinationTags ? "Tag" : "Comment"

    return (
        <span className="flex min-w-0 items-baseline gap-2 text-caption">
            <MiddleTruncate
                value={address}
                hasTooltip={hasTooltip}
                className="font-mono text-fg-muted"
            />
            {reference === null ? null : (
                <TooltipText
                    content={hasTooltip ? reference : null}
                    render={<span className="max-w-1/2 shrink-0 truncate text-fg-faint" />}
                >
                    {`${label} ${reference}`}
                </TooltipText>
            )}
        </span>
    )
}

export type Payee = Pick<ContactRecord, "address" | "reference">

interface ContactPickerProps {
    chain: ChainId
    payee: Payee | null
    ownAddresses: readonly AddressRecord[]
    anchor: RefObject<HTMLElement | null>
    onPick: (payee: Payee) => void
}

export function ContactPicker({ chain, payee, ownAddresses, anchor, onPick }: ContactPickerProps) {
    const contacts = useQuery({
        ...contactQueries.all(),
        select: (rows) => rows.filter((row) => row.chain === chain),
    })
    const rows = contacts.data ?? []
    const picked =
        rows.find((row) => row.address === payee?.address && row.reference === payee.reference) ??
        null
    const ownPicked = ownAddresses.find((row) => row.address === payee?.address) ?? null
    const ownName = ownPicked === null ? null : (ownPicked.label ?? unlabeledName(ownPicked))

    return (
        <Menu>
            <MenuTrigger render={<Button variant="subtle" size="xs" className="max-w-36" />}>
                <Icon name="contacts" />
                <span className="min-w-0 truncate">{picked?.name ?? ownName ?? "Contacts"}</span>
            </MenuTrigger>
            <MenuPopup align="end" anchor={anchor} shouldMatchAnchor>
                {rows.length === 0 ? (
                    <p className="px-2 pt-1.5 pb-1 text-caption text-fg-faint">
                        {`No saved ${chainName(chain)} addresses yet.`}
                    </p>
                ) : (
                    <MenuGroup label="Contacts">
                        {rows.map((row) => (
                            <MenuItem
                                key={row.id}
                                className="py-1"
                                onClick={() => {
                                    onPick(row)
                                }}
                            >
                                <ContactAvatar name={row.name} chain={row.chain} size="sm" />
                                <span className="flex min-w-0 flex-1 flex-col">
                                    <span className="flex min-w-0 items-baseline gap-2">
                                        <span className="max-w-full shrink-0 truncate">
                                            {row.name}
                                        </span>
                                        {row.note === null ? null : (
                                            <span className="min-w-0 truncate text-caption text-fg-faint">
                                                {row.note}
                                            </span>
                                        )}
                                    </span>
                                    <ContactPayee contact={row} hasTooltip={false} />
                                </span>
                                {row.id === picked?.id ? <Icon name="check" /> : null}
                            </MenuItem>
                        ))}
                    </MenuGroup>
                )}
                {ownAddresses.length === 0 ? null : (
                    <MenuGroup label="Your addresses">
                        {ownAddresses.map((row) => (
                            <MenuItem
                                key={row.id}
                                onClick={() => {
                                    onPick({ address: row.address, reference: null })
                                }}
                            >
                                <AddressOption row={row} className="flex-1 text-caption" />
                                {row.id === ownPicked?.id ? <Icon name="check" /> : null}
                            </MenuItem>
                        ))}
                    </MenuGroup>
                )}
            </MenuPopup>
        </Menu>
    )
}

interface ContactTileProps {
    contact: ContactRecord
    onEdit: () => void
    onRemove: () => void
}

function ContactTile({ contact, onEdit, onRemove }: ContactTileProps) {
    return (
        <Row className="rounded-lg bg-surface" onActivate={onEdit}>
            <ContactAvatar name={contact.name} chain={contact.chain} />
            <span className="flex min-w-0 flex-1 flex-col">
                <span className="flex min-w-0 items-center gap-2">
                    <span className="max-w-full truncate text-body font-medium">
                        {contact.name}
                    </span>
                    {contact.note === null ? null : (
                        <TooltipText
                            content={contact.note}
                            render={
                                <span className="min-w-0 truncate text-caption text-fg-faint" />
                            }
                        >
                            {contact.note}
                        </TooltipText>
                    )}
                    <RowActions>
                        <CopyButton value={contact.address} />
                        <Menu>
                            <MenuTrigger render={<Button variant="ghost" size="icon-xs" />}>
                                <Icon name="more" />
                            </MenuTrigger>
                            <MenuPopup align="end">
                                <MenuGroup>
                                    <MenuItem onClick={onEdit}>
                                        <Icon name="rename" />
                                        Edit...
                                    </MenuItem>
                                    <MenuItem tone="danger" onClick={onRemove}>
                                        <Icon name="remove" />
                                        Remove...
                                    </MenuItem>
                                </MenuGroup>
                            </MenuPopup>
                        </Menu>
                    </RowActions>
                </span>
                <ContactPayee contact={contact} />
            </span>
        </Row>
    )
}

const CONTACT_CHANGE_KEYS = [contactKeys.root, txKeys.root]

const NEW_DESCRIPTION = "Save an address you send to, then pick it from the recipient field."

const DUPLICATE_ERROR = "This address is already in your address book."

const LINK_DELAY_MS = 400

interface EnteredReference {
    address: string
    text: string
}

interface ContactDialogProps extends DialogStateProps {
    contact: ContactRecord | null
    chains: readonly ChainId[]
    defaults: Payee & Pick<ContactRecord, "chain">
}

export function ContactDialog({ contact, chains, defaults, ...dialog }: ContactDialogProps) {
    const contacts = useQuery(contactQueries.all())
    const [chain, setChain] = useState<ChainId>(defaults.chain)
    const [name, setName] = useState(contact?.name ?? "")
    const [address, setAddress] = useState(defaults.address)
    const [entered, setEntered] = useState<EnteredReference>({
        address: defaults.address,
        text: defaults.reference ?? "",
    })
    const [note, setNote] = useState(contact?.note ?? "")

    const { hasDestinationTags, hasComments } = chainMeta(chain)
    const trimmedName = name.trim()
    const trimmedAddress = address.trim()
    const trimmedNote = trimmedOrNull(note)

    const deferredAddress = useDeferredValue(trimmedAddress)
    const validation = useQuery(addressQueries.validate(chain, deferredAddress))
    const request = deferredAddress === trimmedAddress ? (validation.data ?? null) : null
    const canonical = request?.address ?? null
    const linkedReference = request?.destinationTag?.toString() ?? request?.comment ?? null
    const isAddressSettled = useSettled(trimmedAddress, LINK_DELAY_MS) === trimmedAddress
    if (
        canonical !== null &&
        canonical !== trimmedAddress &&
        linkedReference !== null &&
        isAddressSettled
    ) {
        setAddress(canonical)
        setEntered({ address: canonical, text: linkedReference })
    }

    const isForThisAddress = entered.address === "" || entered.address === trimmedAddress
    const referenceText = isForThisAddress ? entered.text : ""
    const parsedTag = parseOptionalWhole(
        hasDestinationTags ? referenceText : "",
        MAX_U32,
        "Enter a whole number.",
    )
    const tag = parsedTag.isOk ? parsedTag.value : null
    const reference = hasDestinationTags ? (tag?.toString() ?? null) : trimmedOrNull(referenceText)
    const isDuplicate =
        canonical !== null &&
        (contacts.data ?? []).some(
            (row) =>
                row.id !== contact?.id &&
                row.chain === chain &&
                row.address === canonical &&
                row.reference === reference,
        )

    let addressError: string | null = null
    if (isDuplicate) {
        addressError = DUPLICATE_ERROR
    } else if (validation.isError) {
        addressError = describeFailure(validation.error)
    }

    const isUnchanged =
        canonical === contact?.address &&
        reference === contact.reference &&
        trimmedName === contact.name &&
        trimmedNote === contact.note
    const canSave =
        trimmedName !== "" &&
        canonical !== null &&
        linkedReference === null &&
        parsedTag.isOk &&
        !isDuplicate &&
        !isUnchanged

    const save = useIpcMutation<null>({
        mutationFn: () =>
            contact === null
                ? ipc.addContact(chain, trimmedAddress, reference, trimmedName, trimmedNote)
                : ipc.updateContact(
                      contact.id,
                      trimmedAddress,
                      reference,
                      trimmedName,
                      trimmedNote,
                  ),
        errorTitle: null,
        invalidates: CONTACT_CHANGE_KEYS,
        successToast: contact === null ? "Contact saved" : "Contact updated",
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    let saveError: string | null = null
    if (save.error !== null) {
        saveError = hasCode(save.error, "already_exists")
            ? DUPLICATE_ERROR
            : describeFailure(save.error)
    }

    return (
        <FormDialog
            {...dialog}
            title={contact === null ? "New contact" : "Edit contact"}
            description={contact === null ? NEW_DESCRIPTION : undefined}
            submitLabel={contact === null ? "Add" : "Save"}
            isSubmitDisabled={!canSave}
            isBusy={save.isPending}
            failure={
                saveError === null
                    ? null
                    : {
                          title:
                              contact === null
                                  ? "Could not save the contact"
                                  : "Could not update the contact",
                          message: saveError,
                      }
            }
            onSubmit={() => {
                save.mutate()
            }}
        >
            <div className="flex gap-3">
                <Field label="Name" className="min-w-0 flex-1">
                    <Input
                        autoFocus
                        autoComplete="off"
                        value={name}
                        onChange={(e) => {
                            setName(e.target.value)
                        }}
                    />
                </Field>
                {contact === null && chains.length > 1 ? (
                    <Field label="Chain" className="w-36 shrink-0">
                        <Select<ChainId>
                            value={chain}
                            onValueChange={(next) => {
                                setChain(next)
                                setEntered({ address: "", text: "" })
                            }}
                        >
                            <SelectTrigger className="w-full">
                                <ChainLogo chain={chain} />
                                {chainName(chain)}
                            </SelectTrigger>
                            <SelectPopup>
                                {chains.map((option) => (
                                    <SelectItem key={option} value={option}>
                                        <ChainLogo chain={option} />
                                        {chainName(option)}
                                    </SelectItem>
                                ))}
                            </SelectPopup>
                        </Select>
                    </Field>
                ) : null}
            </div>

            <Field label={`${chainName(chain)} address`} error={addressError}>
                <Input
                    isMono
                    autoComplete="off"
                    spellCheck={false}
                    value={address}
                    attachment={
                        canonical === null || isDuplicate ? null : (
                            <Icon name="check" className="text-ok" />
                        )
                    }
                    onChange={(e) => {
                        setAddress(e.target.value)
                    }}
                />
            </Field>

            {hasDestinationTags || hasComments ? (
                <Field
                    label={hasDestinationTags ? "Optional destination tag" : "Optional comment"}
                    error={parsedTag.isOk ? null : parsedTag.error}
                    hint="Jelly fills it in when you pick this contact."
                >
                    <Input
                        inputMode={hasDestinationTags ? "numeric" : "text"}
                        autoComplete="off"
                        value={referenceText}
                        onChange={(e) => {
                            setEntered({ address: trimmedAddress, text: e.target.value })
                        }}
                    />
                </Field>
            ) : null}

            <Field label="Optional note">
                <Input
                    autoComplete="off"
                    value={note}
                    onChange={(e) => {
                        setNote(e.target.value)
                    }}
                />
            </Field>
        </FormDialog>
    )
}

interface RemoveContactDialogProps extends DialogStateProps {
    contact: ContactRecord
}

function RemoveContactDialog({ contact, ...dialog }: RemoveContactDialogProps) {
    const { chain, address, reference } = contact
    const items: DetailRow[] = [{ label: "Address", value: address, copy: address }]
    if (reference !== null) {
        items.push({
            label: chainMeta(chain).hasDestinationTags ? "Destination tag" : "Comment",
            value: reference,
            copy: reference,
        })
    }

    const remove = useIpcMutation<null>({
        mutationFn: () => ipc.deleteContact(contact.id),
        errorTitle: null,
        invalidates: CONTACT_CHANGE_KEYS,
        successToast: `Removed ${contact.name}`,
        onDone: () => {
            dialog.onOpenChange(false)
        },
    })

    return (
        <FormDialog
            {...dialog}
            size="sm"
            title={`Remove ${contact.name}`}
            submitLabel="Remove"
            isDestructive
            isBusy={remove.isPending}
            failure={
                remove.error === null
                    ? null
                    : {
                          title: "Could not remove the contact",
                          message: describeFailure(remove.error),
                      }
            }
            onSubmit={() => {
                remove.mutate()
            }}
        >
            <DetailList items={items} />
            <p className="text-body text-fg-muted">
                This cannot be undone. Copy what you still need first.
            </p>
        </FormDialog>
    )
}

const SKELETON_ROWS = 4

interface ContactDialogPayload {
    contact: ContactRecord | null
}

function matchesSearch(contact: ContactRecord, query: string): boolean {
    const { name, note, address, reference, chain } = contact
    return [name, note ?? "", address, reference ?? "", chainName(chain)].some((text) =>
        text.toLowerCase().includes(query),
    )
}

export function ContactsView() {
    const chains = useSuspenseQuery(chainQueries.enabled()).data
    const contacts = useQuery(contactQueries.all())
    const [search, setSearch] = useState("")
    const dialog = useDialogPayload<ContactDialogPayload>()
    const removeDialog = useDialogPayload<ContactRecord>()

    const rows = contacts.data ?? []
    const query = search.trim().toLowerCase()
    const matchingContacts = rows.filter((contact) => matchesSearch(contact, query))
    const groups = allChains()
        .map((chain) => ({
            chain,
            members: matchingContacts.filter((contact) => contact.chain === chain),
        }))
        .filter((group) => group.members.length > 0)
    const defaultChain = chains.at(0)

    const addButton = (
        <Button
            size="sm"
            disabled={defaultChain === undefined}
            onClick={() => {
                dialog.show({ contact: null })
            }}
        >
            <Icon name="add" />
            Add contact
        </Button>
    )

    return (
        <Panel className="min-w-0 flex-1">
            <PanelHeader
                title="Address book"
                count={rows.length}
                actions={
                    rows.length === 0 ? undefined : (
                        <>
                            <SearchInput value={search} onValueChange={setSearch} />
                            {addButton}
                        </>
                    )
                }
            />

            <PanelBody className="flex flex-col gap-1">
                <ListStatus
                    state={contacts}
                    isEmpty={rows.length === 0}
                    errorTitle="Could not load the address book"
                    emptyTitle="No contacts yet"
                    emptyDescription="Save the addresses you send to, then pick them from the recipient field when you send."
                    emptyAction={addButton}
                    skeletonRowCount={SKELETON_ROWS}
                    emptyClassName="flex-1"
                >
                    {groups.length === 0 ? (
                        <EmptyState
                            className="flex-1"
                            title="No contacts match your search"
                            description="Search by name, note, address, or chain."
                        />
                    ) : (
                        groups.map((group) => (
                            <section key={group.chain}>
                                <h3 className="flex items-center gap-2 px-2 pt-2 pb-1.5 text-caption font-medium text-fg-muted">
                                    <ChainLogo chain={group.chain} className="size-icon-md" />
                                    {chainName(group.chain)}
                                    <span className="text-fg-faint tabular-nums">
                                        {group.members.length}
                                    </span>
                                </h3>
                                <div className="grid grid-cols-[repeat(auto-fill,minmax(--spacing(72),1fr))] gap-1.5">
                                    {group.members.map((contact) => (
                                        <ContactTile
                                            key={contact.id}
                                            contact={contact}
                                            onEdit={() => {
                                                dialog.show({ contact })
                                            }}
                                            onRemove={() => {
                                                removeDialog.show(contact)
                                            }}
                                        />
                                    ))}
                                </div>
                            </section>
                        ))
                    )}
                </ListStatus>
            </PanelBody>

            {dialog.payload === null || defaultChain === undefined ? null : (
                <ContactDialog
                    key={dialog.key}
                    {...dialog.props}
                    contact={dialog.payload.contact}
                    chains={chains}
                    defaults={
                        dialog.payload.contact ?? {
                            chain: defaultChain,
                            address: "",
                            reference: null,
                        }
                    }
                />
            )}
            {removeDialog.payload === null ? null : (
                <RemoveContactDialog
                    key={removeDialog.key}
                    {...removeDialog.props}
                    contact={removeDialog.payload}
                />
            )}
        </Panel>
    )
}
