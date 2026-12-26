import type { ComponentProps } from "react";
import { cn } from "../../shared/lib/cn";
import { Card } from "../../shared/ui/Card";

/**
 * A card of the overview: `OverviewCardTitle` and one block below it. The cards of a row are as high
 * as the highest of them, so the block stands in the middle of the room the title leaves.
 */
export function OverviewCard({ className, ...props }: ComponentProps<typeof Card>) {
  return <Card padding="md" className={cn("flex flex-col [&>:last-child]:my-auto", className)} {...props} />;
}
