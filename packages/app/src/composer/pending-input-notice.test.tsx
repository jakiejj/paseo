// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PendingInputNotice } from "./pending-input-notice";

const theme = vi.hoisted(() => ({
  colors: { foregroundMuted: "#888" },
  fontSize: { sm: 13 },
  spacing: [0, 4, 8, 12, 16],
}));

vi.mock("react-native-unistyles", () => ({
  StyleSheet: {
    create: (factory: unknown) => (typeof factory === "function" ? factory(theme) : factory),
  },
  useUnistyles: () => ({ theme }),
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) =>
      ({
        "composer.pendingInput.notice": "Waiting for your answer — sending will skip it",
      })[key] ?? key,
  }),
}));

const noop = () => {};

describe("PendingInputNotice", () => {
  afterEach(cleanup);

  it("says a question or permission is waiting and that sending skips it", () => {
    render(<PendingInputNotice onPress={noop} />);
    expect(screen.getByText("Waiting for your answer — sending will skip it")).toBeTruthy();
  });

  it("calls onPress when tapped, so the timeline can scroll to the waiting card", () => {
    const onPress = vi.fn();
    render(<PendingInputNotice onPress={onPress} />);
    fireEvent.click(screen.getByTestId("composer-pending-input-notice"));
    expect(onPress).toHaveBeenCalledTimes(1);
  });
});
