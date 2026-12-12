"""Phone alerts through a Telegram bot. Token and chat id live in .env and are never printed.

  python -m src.notify chatid     after you message your bot "hello": prints your chat id for .env
  python -m src.notify test       sends a test message

If Telegram isn't set up, messages only go to logs/bot.log; nothing fails.
"""
from __future__ import annotations

import json
import os
import sys
import urllib.parse
import urllib.request

from dotenv import load_dotenv

from src.config import ROOT


def _creds() -> tuple[str | None, str | None]:
    load_dotenv(ROOT / ".env", override=True)
    return os.getenv("TELEGRAM_BOT_TOKEN") or None, os.getenv("TELEGRAM_CHAT_ID") or None


def enabled() -> bool:
    return all(_creds())


def send(text: str) -> bool:
    token, chat = _creds()
    if not (token and chat):
        return False
    data = urllib.parse.urlencode({"chat_id": chat, "text": text[:4000]}).encode()
    try:
        with urllib.request.urlopen(f"https://api.telegram.org/bot{token}/sendMessage", data=data, timeout=15) as r:
            return json.load(r).get("ok", False)
    except Exception:  # noqa: BLE001  (an alert failing must never crash the bot)
        return False


def main() -> int:
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    token, chat = _creds()
    if not token:
        print("TELEGRAM_BOT_TOKEN is not filled in .env")
        return 1
    if cmd == "chatid":
        with urllib.request.urlopen(f"https://api.telegram.org/bot{token}/getUpdates", timeout=15) as r:
            upd = json.load(r).get("result", [])
        chats = {(u.get("message") or {}).get("chat", {}).get("id") for u in upd} - {None}
        print(f"chat id(s): {sorted(chats)}" if chats else "No messages yet: send your bot 'hello' in Telegram first.")
        return 0
    if cmd == "test":
        if not chat:
            print("TELEGRAM_CHAT_ID is not filled in .env (run: python -m src.notify chatid)")
            return 1
        ok = send("Test from your Trading-new bot: phone alerts are working.")
        print("sent" if ok else "Telegram refused the message: check the token and chat id in .env")
        return 0 if ok else 1
    print(__doc__)
    return 1


if __name__ == "__main__":
    sys.exit(main())
