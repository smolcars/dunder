import { render } from "@solidjs/web";

import "./styles.css";
import { App } from "./App.tsx";

const root = document.getElementById("root");
if (root === null) {
  throw new Error("Missing #root mount element");
}

render(() => <App />, root);
