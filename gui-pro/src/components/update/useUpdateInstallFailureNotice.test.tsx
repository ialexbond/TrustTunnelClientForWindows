import { describe, it, expect, vi, beforeEach } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import i18n from "../../shared/i18n";
import { renderWithProviders as render } from "../../test/test-utils";
import { useUpdateInstallFailureNotice } from "./useUpdateInstallFailureNotice";

function Probe() {
  useUpdateInstallFailureNotice();
  return null;
}

describe("useUpdateInstallFailureNotice", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    i18n.changeLanguage("ru");
  });

  it("после неустановившегося обновления говорит, что файл программы был занят", async () => {
    vi.mocked(invoke).mockResolvedValue(true);
    render(<Probe />);

    // The snackbar fades in: wait for the visible phase, as the update card's tests do.
    await waitFor(() =>
      expect(
        screen.getByText(
          "Обновление не установилось: файл программы был занят. Попробуйте ещё раз.",
        ),
      ).toBeVisible(),
    );
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("take_update_install_failure");
  });

  it("говорит то же по-английски", async () => {
    i18n.changeLanguage("en");
    vi.mocked(invoke).mockResolvedValue(true);
    render(<Probe />);

    await waitFor(() =>
      expect(
        screen.getByText(
          "The update was not installed: a program file was in use. Please try again.",
        ),
      ).toBeVisible(),
    );
  });

  it("молчит, когда отметки нет", async () => {
    vi.mocked(invoke).mockResolvedValue(false);
    render(<Probe />);

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("take_update_install_failure"));
    expect(screen.queryByText(i18n.t("about.update_not_installed"))).not.toBeInTheDocument();
  });

  it("молчит, когда команда не ответила", async () => {
    vi.mocked(invoke).mockRejectedValue(new Error("unavailable"));
    render(<Probe />);

    await waitFor(() => expect(invoke).toHaveBeenCalledWith("take_update_install_failure"));
    expect(screen.queryByText(i18n.t("about.update_not_installed"))).not.toBeInTheDocument();
  });

  it("спрашивает один раз, даже если компонент перерисовался", async () => {
    vi.mocked(invoke).mockResolvedValue(false);
    const { rerender } = render(<Probe />);
    rerender(<Probe />);

    await waitFor(() => expect(invoke).toHaveBeenCalledTimes(1));
  });
});
