import "ag-grid-community/styles/ag-grid.css";
import "ag-grid-community/styles/ag-theme-quartz.css";
import "./index.css";

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { Store } from "./store";
import { ThemeProvider } from "./theme";

const store = new Store();
const client = new QueryClient({ defaultOptions: { queries: { retry: 2 } } });

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ThemeProvider>
      <QueryClientProvider client={client}>
        <App store={store} />
      </QueryClientProvider>
    </ThemeProvider>
  </StrictMode>,
);
