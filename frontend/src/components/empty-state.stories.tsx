import type { Meta, StoryObj } from "@storybook/react-vite";
import { expect, within } from "storybook/test";
import { KeyRound } from "lucide-react";
import { EmptyState } from "./empty-state";

const meta = {
  title: "Components/EmptyState",
  component: EmptyState,
  tags: ["autodocs"],
  argTypes: {
    icon: {
      control: false,
      table: {
        type: { summary: "LucideIcon" },
      },
    },
  },
  args: {
    icon: KeyRound,
    title: "No active API keys",
    description: "Create a scoped key to start routing traffic through the load balancer.",
  },
} satisfies Meta<typeof EmptyState>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = {
  play: async ({ canvasElement }) => {
    const canvas = within(canvasElement);
    await expect(canvas.getByText("No active API keys")).toBeVisible();
    await expect(
      canvas.getByText("Create a scoped key to start routing traffic through the load balancer."),
    ).toBeVisible();
    await expect(canvasElement.querySelector("svg")).not.toBeNull();
  },
};

export const Minimal: Story = {
  args: {
    title: "No requests recorded yet",
    description: undefined,
  },
  play: async ({ canvasElement }) => {
    const canvas = within(canvasElement);
    await expect(canvas.getByText("No requests recorded yet")).toBeVisible();
    await expect(canvasElement.querySelector("svg")).not.toBeNull();
  },
};
