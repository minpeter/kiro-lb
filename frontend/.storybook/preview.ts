import type { Preview } from "@storybook/react-vite";
import { createElement } from "react";
import "../src/index.css";

const preview: Preview = {
  parameters: {
    backgrounds: {
      options: {
        dark: { name: "Dark", value: "#000000" },
        light: { name: "Light", value: "#ffffff" },
      },
    },
    controls: {
      matchers: {
        color: /(background|color)$/i,
        date: /Date$/i,
      },
    },
    layout: "padded",
  },
  initialGlobals: {
    backgrounds: { value: "dark" },
  },
  decorators: [
    (Story, context) => {
      const bg = context.globals?.backgrounds?.value;
      const isDark = bg !== "light";
      if (typeof document !== "undefined") {
        document.documentElement.classList.toggle("dark", isDark);
        document.documentElement.style.colorScheme = isDark ? "dark" : "light";
      }
      return createElement(
        "div",
        {
          className: isDark
            ? "dark rounded-lg bg-background p-4 text-foreground"
            : "rounded-lg bg-background p-4 text-foreground",
        },
        createElement(Story),
      );
    },
  ],
};

export default preview;
