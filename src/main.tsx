import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import Chrome from "./Chrome";
import LocalEditor from "./LocalEditor";

const view = new URLSearchParams(window.location.search).get("view");
const isChrome = view === "chrome";
const isEditor = view === "editor";
document.documentElement.classList.toggle("desktop-chrome-mode", isChrome);
document.documentElement.classList.toggle("local-editor-mode", isEditor);

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {isChrome ? <Chrome /> : isEditor ? <LocalEditor /> : <App />}
  </React.StrictMode>,
);
