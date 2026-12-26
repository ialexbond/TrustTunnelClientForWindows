import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { SessionNote } from "./SessionNote";

describe("SessionNote", () => {
  it("renders its text visibly as a note", () => {
    render(<SessionNote>On for this connection right now</SessionNote>);
    const note = screen.getByRole("note");
    expect(note).toBeVisible();
    expect(note).toHaveTextContent("On for this connection right now");
  });

  it("uses the emphasized active-state style, not the muted helper style", () => {
    render(<SessionNote>x</SessionNote>);
    const note = screen.getByRole("note");
    expect(note).toHaveAttribute("data-session-note", "true");
    expect(note.className).toContain("--color-status-info");
    expect(note.className).not.toContain("--color-text-muted");
    expect(note.getAttribute("style") ?? "").not.toContain("--color-text-muted");
  });

  it("takes colours from tokens only, never a hex value", () => {
    render(<SessionNote>x</SessionNote>);
    const note = screen.getByRole("note");
    expect(`${note.className} ${note.getAttribute("style") ?? ""}`).not.toMatch(/#[0-9a-f]{3,8}\b/i);
  });

  it("keeps the caller's id so a switch can point at it with aria-describedby", () => {
    render(<SessionNote id="n1">x</SessionNote>);
    expect(screen.getByRole("note")).toHaveAttribute("id", "n1");
  });

  it("hides the decorative marker from assistive technology", () => {
    render(<SessionNote>x</SessionNote>);
    const marker = screen.getByRole("note").querySelector("[aria-hidden='true']");
    expect(marker).not.toBeNull();
  });
});
