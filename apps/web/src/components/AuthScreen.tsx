import { createSignal, onMount, Show } from "solid-js";
import { MessageCircle } from "lucide-solid";
import { ApiError, discordLoginUrl, getCurrentUser } from "../lib/music-service";

export default function AuthScreen() {
  const [notice, setNotice] = createSignal("");
  const [redirecting, setRedirecting] = createSignal(false);

  onMount(() => {
    void getCurrentUser().then(() => {
      if (!redirecting()) window.location.replace("/");
    }).catch((error: unknown) => {
      if (!(error instanceof ApiError && error.status === 401)) {
        setNotice("Wotohaに接続できませんでした。ローカルのバックエンドが起動しているか確認してください。");
      }
    });
  });

  function signIn() {
    setRedirecting(true);
    setNotice("Discordに移動しています…");
    window.location.assign(discordLoginUrl());
  }

  return (
    <main class="auth-page">
      <section class="auth-card" aria-labelledby="auth-title">
        <a class="auth-brand" href="/" aria-label="Wotoha home">
          <img src="/wotoha-icon.webp" alt="" width="54" height="54" />
          <span>Wotoha</span>
        </a>

        <h1 id="auth-title">Welcome back</h1>
        <p class="auth-description">Sign in to Wotoha with your Discord account.</p>
        <button class="auth-discord" type="button" disabled={redirecting()} onClick={signIn}>
          <MessageCircle size={18} />
          {redirecting() ? "Connecting to Discord…" : "Continue with Discord"}
        </button>
        <Show when={notice()}>
          <p class="auth-notice" role="status">{notice()}</p>
        </Show>
      </section>
    </main>
  );
}
