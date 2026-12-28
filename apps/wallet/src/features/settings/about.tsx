import { useSuspenseQueries } from "@tanstack/react-query"

import { ipc } from "@/ipc/client.ts"
import { appQueries } from "@/query/app.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { Button } from "@/ui/button.tsx"
import { Icon } from "@/ui/icon.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { DetailList } from "@/widgets/copyable.tsx"

export function AboutView() {
    const [version, dataDir] = useSuspenseQueries({
        queries: [appQueries.version(), appQueries.dataDir()],
    })
    const openDownloads = useIpcMutation({
        mutationFn: ipc.openDownloadPage,
        errorTitle: "Could not open the browser",
    })

    return (
        <>
            <SectionHeader
                level="page"
                title="About"
                description="Jelly stores your keys on this device. It supports mainnet only."
            />

            <div className="space-y-3">
                <DetailList
                    items={[
                        { label: "Version", value: version.data },
                        { label: "Data directory", value: dataDir.data, copy: dataDir.data },
                    ]}
                />

                <p className="text-caption text-fg-faint">
                    Jelly stores wallet files and logs here.
                </p>

                <div className="flex items-center justify-between gap-3">
                    <p className="text-caption text-fg-muted">
                        Jelly does not check for updates. The download page shows the newest
                        version.
                    </p>
                    <Button
                        variant="secondary"
                        size="sm"
                        isLoading={openDownloads.isPending}
                        onClick={() => {
                            openDownloads.mutate()
                        }}
                    >
                        <Icon name="external" />
                        Open download page
                    </Button>
                </div>
            </div>
        </>
    )
}
