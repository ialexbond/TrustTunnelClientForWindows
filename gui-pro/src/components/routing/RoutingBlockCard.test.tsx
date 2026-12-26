import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import i18n from "../../shared/i18n";
import { RoutingBlockCard } from "./RoutingBlockCard";
import type { RuleEntry, RouteAction, GeoDataStatus, GeoDataIndex } from "./useRoutingState";

// Mock child components to simplify testing
vi.mock("./RuleEntryRow", () => ({
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  RuleEntryRow: ({ entry, onRemove, onMove, currentAction }: any) => (
    <div data-testid={`rule-entry-${entry.id}`}>
      <span>{entry.value}</span>
      <button onClick={() => onRemove(entry.id)} data-testid={`remove-${entry.id}`}>remove</button>
      <button onClick={() => onMove(entry.id, currentAction === "direct" ? "proxy" : "direct")} data-testid={`move-${entry.id}`}>move</button>
    </div>
  ),
}));

// Group entries (geosite / iplist_group) render via GroupChip; mock it to expose the branch +
// the wired label / onRemove / onMove without pulling in the real OverflowMenu portal.
vi.mock("./GroupChip", () => ({
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  GroupChip: ({ entry, label, onRemove, onMove, currentAction }: any) => (
    <div data-testid={`group-chip-${entry.id}`}>
      <span>{label}</span>
      <button onClick={() => onRemove(entry.id)} data-testid={`chip-remove-${entry.id}`}>remove</button>
      <button
        onClick={() => onMove(entry.id, currentAction === "direct" ? "proxy" : "direct")}
        data-testid={`chip-move-${entry.id}`}
      >
        move
      </button>
    </div>
  ),
}));

vi.mock("./AddRuleInput", () => ({
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  AddRuleInput: ({ action }: any) => (
    <div data-testid={`add-rule-input-${action}`}>add-rule-input</div>
  ),
}));

describe("RoutingBlockCard", () => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onAdd: any;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onRemove: any;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let onMove: any;

  const defaultGeoStatus: GeoDataStatus = {
    downloaded: false,
    geoip_exists: false,
    geosite_exists: false,
    geoip_categories_count: 0,
    geosite_categories_count: 0,
  };

  const defaultGeoCategories: GeoDataIndex = {
    geoip: [],
    geosite: [],
  };

  const sampleEntries: RuleEntry[] = [
    { id: "1", type: "domain", value: "example.com" },
    { id: "2", type: "ip", value: "1.2.3.4" },
    { id: "3", type: "geosite", value: "geosite:category-ads" },
  ];

  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
    onAdd = vi.fn();
    onRemove = vi.fn();
    onMove = vi.fn();
  });

  function renderCard(overrides: {
    action?: RouteAction;
    entries?: RuleEntry[];
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    iplistGroups?: any;
  } = {}) {
    return render(
      <RoutingBlockCard
        action={overrides.action ?? "direct"}
        entries={overrides.entries ?? sampleEntries}
        geodataStatus={defaultGeoStatus}
        geodataCategories={defaultGeoCategories}
        iplistGroups={overrides.iplistGroups ?? []}
        onAdd={onAdd}
        onRemove={onRemove}
        onMove={onMove}
        onEnsureGroupCache={vi.fn()}
      />,
    );
  }

  it("renders direct card with correct title", () => {
    renderCard({ action: "direct" });
    expect(screen.getByText("Напрямую")).toBeInTheDocument();
  });

  it("provides a visible themed scrollbar without jumping on passive load or removal", () => {
    const props = {
      action: "direct" as const,
      geodataStatus: defaultGeoStatus,
      geodataCategories: defaultGeoCategories,
      iplistGroups: [], onAdd, onRemove, onMove, onEnsureGroupCache: vi.fn(),
    };
    const { rerender } = render(<RoutingBlockCard {...props} entries={sampleEntries} />);
    const list = screen.getByRole("region", { name: "Напрямую" });
    expect(list).toHaveClass("scroll-visible", "routing-list-scrollbar");
    Object.defineProperty(list, "scrollHeight", { configurable: true, value: 900 });
    list.scrollTop = 75;
    rerender(<RoutingBlockCard {...props} entries={[...sampleEntries, { id: "loaded", type: "domain", value: "loaded.example.com" }]} />);
    expect(list.scrollTop).toBe(75);
    rerender(<RoutingBlockCard {...props} entries={sampleEntries.slice(1)} />);
    expect(list.scrollTop).toBe(75);
  });

  it("renders proxy card with correct title", () => {
    renderCard({ action: "proxy" });
    expect(screen.getByText("Через VPN")).toBeInTheDocument();
  });

  // Третьей карточки — «Заблокировать» — больше нет: блокировка сайтов удалена 2026-09-03.
  // Отдельного теста «её нет» здесь не заводим: `RouteAction` знает два направления, поэтому
  // такую карточку невозможно даже попросить нарисовать — это ошибка типов, а не красный тест.
  // Что карточки нет НА ВКЛАДКЕ, проверяет RoutingPanel.test.tsx, и вот там это может сломаться.

  it("shows description text for direct action", () => {
    renderCard({ action: "direct" });
    // Description should be visible (not collapsed)
    expect(screen.getByText(/минуя VPN-туннель/)).toBeInTheDocument();
  });

  // D-17 / D-05: the browser's own secure DNS bypasses the direct-list DNS rules whatever the
  // Kill Switch state, so the hint lives on the «Напрямую» card only (one feature, one place).
  describe("secure DNS hint (D-17)", () => {
    it("shows the secure DNS hint only in the direct card", () => {
      const { unmount } = renderCard({ action: "direct" });
      expect(screen.getByText(/Безопасный DNS/)).toBeVisible();
      unmount();
      renderCard({ action: "proxy" });
      expect(screen.queryByText(/Безопасный DNS/)).not.toBeInTheDocument();
    });

    it("keeps the hint in the direct card when the card is redundant, and hides it when collapsed", () => {
      render(
        <RoutingBlockCard
          action="direct"
          vpnMode="selective"
          entries={sampleEntries}
          geodataStatus={defaultGeoStatus}
          geodataCategories={defaultGeoCategories}
          iplistGroups={[]}
          onAdd={onAdd}
          onRemove={onRemove}
          onMove={onMove}
          onEnsureGroupCache={vi.fn()}
        />,
      );
      expect(screen.getByText(i18n.t("routing.redundantHint"))).toBeVisible();
      expect(screen.getByText(/Безопасный DNS/)).toBeVisible();
      fireEvent.click(screen.getByRole("button", { name: /Напрямую/ }));
      expect(screen.queryByText(/Безопасный DNS/)).not.toBeInTheDocument();
    });

    it("names the browser's secure DNS and the direct list in both languages", () => {
      const ru = i18n.t("routing.directDnsHint", { lng: "ru" });
      const en = i18n.t("routing.directDnsHint", { lng: "en" });
      expect(ru).not.toBe("routing.directDnsHint");
      expect(en).not.toBe("routing.directDnsHint");
      expect(ru).toContain("Безопасный DNS");
      expect(ru).toContain("Напрямую");
      expect(en).toContain("Secure DNS");
      expect(en).toContain("Direct");
      expect(ru).not.toMatch(/Kill Switch/i);
      expect(en).not.toMatch(/Kill Switch/i);
    });
  });

  // ROUTE-10. «Трафик к этим адресам» did unearned work: a user who typed `maxmind.com` read «this
  // address» as the site, and what the app delivered was one exact host plus its `www.` twin. The
  // backend now routes the site and every subdomain of it, so BOTH cards have to say the scope out
  // loud — a description that undersells a promise the app keeps is the same class of untruth as
  // one that oversells a promise it does not, and the user acts on the text, not on the code.
  it.each(["direct", "proxy"] as const)(
    "the %s card states that a domain covers its subdomains",
    (action) => {
      renderCard({ action });
      expect(screen.getByText(/поддомены/)).toBeInTheDocument();
    },
  );

  it("renders all rule entries", () => {
    renderCard();
    expect(screen.getByText("example.com")).toBeInTheDocument();
    expect(screen.getByText("1.2.3.4")).toBeInTheDocument();
    expect(screen.getByText("geosite:category-ads")).toBeInTheDocument();
  });

  it("renders group entries (geosite / iplist_group) via GroupChip, plain rules via RuleEntryRow", () => {
    renderCard();
    // geosite (id 3) goes through GroupChip; domain (1) / ip (2) stay RuleEntryRow.
    expect(screen.getByTestId("group-chip-3")).toBeInTheDocument();
    expect(screen.getByTestId("rule-entry-1")).toBeInTheDocument();
    expect(screen.getByTestId("rule-entry-2")).toBeInTheDocument();
    expect(screen.queryByTestId("rule-entry-3")).not.toBeInTheDocument();
    expect(screen.queryByTestId("group-chip-1")).not.toBeInTheDocument();
  });

  it("labels an iplist_group chip from the iplistGroups descriptor", () => {
    renderCard({
      action: "proxy",
      entries: [{ id: "g1", type: "iplist_group", value: "iplist_group:games" }],
      iplistGroups: [{ id: "games", label: "Игры" }],
    });
    expect(screen.getByTestId("group-chip-g1")).toBeInTheDocument();
    expect(screen.getByText("Игры")).toBeInTheDocument();
  });

  it("moves a group chip with the correct actions", () => {
    renderCard({ action: "proxy", entries: [{ id: "g2", type: "geosite", value: "geosite:youtube" }] });
    fireEvent.click(screen.getByTestId("chip-move-g2"));
    expect(onMove).toHaveBeenCalledWith("proxy", "direct", "g2");
  });

  it("removes a group chip with the correct action and id", () => {
    renderCard({ action: "proxy", entries: [{ id: "g3", type: "geosite", value: "geosite:discord" }] });
    fireEvent.click(screen.getByTestId("chip-remove-g3"));
    expect(onRemove).toHaveBeenCalledWith("proxy", "g3");
  });

  it("renders empty state when no entries", () => {
    renderCard({ entries: [] });
    expect(screen.getByText("Нет записей")).toBeInTheDocument();
  });

  it("renders AddRuleInput for the action", () => {
    renderCard({ action: "proxy" });
    expect(screen.getByTestId("add-rule-input-proxy")).toBeInTheDocument();
  });

  it("collapses content when header is clicked", () => {
    renderCard();
    // Initially content is visible
    expect(screen.getByText("example.com")).toBeInTheDocument();

    // Click header button to collapse
    const headerButton = screen.getByRole("button", { name: /напрямую/i });
    fireEvent.click(headerButton);

    // Content should be hidden
    expect(screen.queryByText("example.com")).not.toBeInTheDocument();
  });

  it("expands content when header is clicked again after collapse", () => {
    renderCard();

    const headerButton = screen.getByRole("button", { name: /напрямую/i });
    // Collapse
    fireEvent.click(headerButton);
    expect(screen.queryByText("example.com")).not.toBeInTheDocument();

    // Expand
    fireEvent.click(headerButton);
    expect(screen.getByText("example.com")).toBeInTheDocument();
  });

  it("calls onRemove with correct action and id when entry remove is clicked", () => {
    renderCard({ action: "direct" });
    fireEvent.click(screen.getByTestId("remove-1"));
    expect(onRemove).toHaveBeenCalledWith("direct", "1");
  });

  it("calls onMove with correct actions when entry move is clicked", () => {
    renderCard({ action: "direct" });
    fireEvent.click(screen.getByTestId("move-1"));
    expect(onMove).toHaveBeenCalledWith("direct", "proxy", "1");
  });

  it("does not render entries or AddRuleInput when collapsed", () => {
    renderCard();
    const headerButton = screen.getByRole("button", { name: /напрямую/i });
    fireEvent.click(headerButton);

    expect(screen.queryByTestId("add-rule-input-direct")).not.toBeInTheDocument();
    expect(screen.queryByTestId("rule-entry-1")).not.toBeInTheDocument();
  });

  it("renders AddRuleInput for direct action", () => {
    renderCard({ action: "direct" });
    expect(screen.getByTestId("add-rule-input-direct")).toBeInTheDocument();
  });

  it("renders AddRuleInput for proxy action", () => {
    renderCard({ action: "proxy" });
    expect(screen.getByTestId("add-rule-input-proxy")).toBeInTheDocument();
  });
});
