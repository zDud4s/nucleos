import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { FilterSheet } from "./FilterSheet";

describe("FilterSheet", () => {
  it("opens the filters in a sheet named Filtro", () => {
    render(
      <FilterSheet>
        <p>Controls</p>
      </FilterSheet>,
    );
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Filtro" }));
    expect(screen.getByRole("dialog", { name: "Filtro" })).toBeTruthy();
    expect(screen.getByText("Controls")).toBeTruthy();
  });

  it("counts the active filters and clears them", () => {
    const onClear = vi.fn();
    render(
      <FilterSheet active={2} onClear={onClear}>
        <p>Controls</p>
      </FilterSheet>,
    );
    fireEvent.click(screen.getByRole("button", { name: "Filtro (2)" }));
    fireEvent.click(screen.getByRole("button", { name: "Limpar" }));
    expect(onClear).toHaveBeenCalledTimes(1);
  });

  it("offers no Limpar while nothing is on, and Fechar closes", () => {
    render(<FilterSheet onClear={() => undefined}>x</FilterSheet>);
    fireEvent.click(screen.getByRole("button", { name: "Filtro" }));
    expect(screen.queryByRole("button", { name: "Limpar" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Fechar" }));
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
