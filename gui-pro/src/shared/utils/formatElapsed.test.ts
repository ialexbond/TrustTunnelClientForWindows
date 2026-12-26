import { describe, it, expect } from "vitest";
import { formatElapsed } from "./formatElapsed";

describe("formatElapsed", () => {
  it("formats seconds as m:ss", () => {
    expect(formatElapsed(5)).toBe("0:05");
    expect(formatElapsed(65)).toBe("1:05");
    expect(formatElapsed(3600)).toBe("60:00");
  });

  it("clamps negative and fractional input", () => {
    expect(formatElapsed(-3)).toBe("0:00");
    expect(formatElapsed(65.9)).toBe("1:05");
  });
});
