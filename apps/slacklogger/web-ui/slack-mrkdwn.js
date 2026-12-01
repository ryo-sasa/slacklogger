"use strict";

// The approved viewer's small Slack renderer: untrusted strings only enter text
// nodes. Archive links are inert labels; rendering never fetches remote content.
// The only images are custom emoji that this origin stores.
(function expose(factory) {
  const renderer = factory();
  if (typeof module !== "undefined" && module.exports) module.exports = renderer;
  else window.SlackMessageRenderer = renderer;
})(function createRenderer() {
  const emoji = Object.freeze({
    white_check_mark: "✅", heavy_check_mark: "✔️", ballot_box_with_check: "☑️", check: "✔️",
    x: "❌", negative_squared_cross_mark: "❎", warning: "⚠️", exclamation: "❗", question: "❓",
    eyes: "👀", pray: "🙏", bow: "🙇", bowing_man: "🙇‍♂️", bowing_woman: "🙇‍♀️",
    "+1": "👍", thumbsup: "👍", "-1": "👎", thumbsdown: "👎", ok_hand: "👌", clap: "👏",
    raised_hands: "🙌", wave: "👋", muscle: "💪", point_right: "👉", point_left: "👈", pointing_up: "☝️",
    smile: "😄", smiling_face_with_3_hearts: "🥰", smiley: "😃", slightly_smiling_face: "🙂", blush: "😊",
    grinning: "😀", grin: "😁", joy: "😂", laughing: "😆", sweat_smile: "😅", thinking_face: "🤔",
    sob: "😭", cry: "😢", relieved: "😌", sweat: "😓", angry: "😠", sunglasses: "😎",
    heart: "❤️", blue_heart: "💙", green_heart: "💚", yellow_heart: "💛", purple_heart: "💜",
    tada: "🎉", confetti_ball: "🎊", sparkles: "✨", star: "⭐", star2: "🌟", fire: "🔥", rocket: "🚀",
    memo: "📝", pencil: "📝", pencil2: "✏️", page_facing_up: "📄", clipboard: "📋", pushpin: "📌",
    bell: "🔔", loudspeaker: "📢", megaphone: "📣", email: "✉️", envelope: "✉️", incoming_envelope: "📨",
    calendar: "📅", date: "📅", hourglass: "⌛", hourglass_flowing_sand: "⏳", alarm_clock: "⏰",
    lock: "🔒", unlock: "🔓", key: "🔑", link: "🔗", computer: "💻", gear: "⚙️", wrench: "🔧",
    robot_face: "🤖", books: "📚", book: "📖", bulb: "💡", mag: "🔍", coffee: "☕", handshake: "🤝",
    hundred_points: "💯", "100": "💯", information_source: "ℹ️", no_entry: "⛔", stop_sign: "🛑",
    rotating_light: "🚨", arrow_right: "➡️", arrow_left: "⬅️", arrow_up: "⬆️", arrow_down: "⬇️",
    red_circle: "🔴", large_blue_circle: "🔵", green_circle: "🟢", large_orange_circle: "🟠",
    "skin-tone-2": "🏻", "skin-tone-3": "🏼", "skin-tone-4": "🏽", "skin-tone-5": "🏾", "skin-tone-6": "🏿",
  });
  function decodeText(value) {
    return value.replace(/&(amp|lt|gt);/g, (_, entity) => ({ amp: "&", lt: "<", gt: ">" })[entity]);
  }
  // Only this origin's emoji route can supply an image.
  const IMAGE_PATH = /^\/api\/v1\/workspaces\/[0-9a-f-]{36}\/emoji\/[0-9a-f]{64}$/;
  // `found` is {text} for a name that stands for a standard emoji, or {src}.
  // An image that cannot load becomes `fallback()`, which shows the name.
  function emojiNode(doc, found, label, options = {}) {
    if (typeof found.text === "string") {
      const node = doc.createElement("span"); node.className = options.className || "message-emoji";
      node.setAttribute("role", "img"); node.setAttribute("aria-label", label);
      if (options.title !== false) node.title = label;
      node.textContent = found.text; return node;
    }
    if (typeof found.src !== "string" || !IMAGE_PATH.test(found.src)) return null;
    const image = doc.createElement("img"); image.className = "custom-emoji"; image.alt = label;
    if (options.title !== false) image.title = label;
    image.width = 20; image.height = 20; image.loading = "lazy"; image.decoding = "async"; image.referrerPolicy = "no-referrer";
    image.addEventListener("error", () => image.replaceWith(options.fallback ? options.fallback() : doc.createTextNode(label)), { once: true });
    image.src = found.src; return image;
  }
  // Custom names may be Japanese, so any `:name:` is looked up. A name that is
  // not known consumes only its first colon.
  function appendText(doc, target, text, context) {
    let from = 0;
    if (context.emoji) {
      for (const match of text.matchAll(/:(?=([^\s:<>]{1,100}):)/g)) {
        if (match.index < from) continue;
        const found = context.emoji(match[1]), label = `:${match[1]}:`;
        const node = found && emojiNode(doc, found, label);
        if (!node) continue;
        target.append(doc.createTextNode(text.slice(from, match.index)), node);
        from = match.index + label.length;
      }
    }
    target.append(doc.createTextNode(text.slice(from)));
  }
  function inline(doc, target, text, context, depth = 0) {
    const pattern = /`[^`\n]{1,4096}`|<[^<>\n]{1,4096}>|:[a-zA-Z0-9_+\-]{1,64}:|\*[^*\n]{1,4096}\*|_[^_\n]{1,4096}_|~[^~\n]{1,4096}~/g;
    let offset = 0;
    const literal = value => appendText(doc, target, decodeText(value), context);
    for (const match of text.matchAll(pattern)) {
      const token = match[0];
      let node = null;
      if (token[0] === "`") {
        node = doc.createElement("code"); node.className = "message-inline-code";
        node.textContent = decodeText(token.slice(1, -1));
      } else if (token[0] === ":" && Object.hasOwn(emoji, token.slice(1, -1))) {
        node = doc.createElement("span"); node.className = "message-emoji";
        node.setAttribute("role", "img"); node.setAttribute("aria-label", token);
        node.title = token; node.textContent = emoji[token.slice(1, -1)];
      } else if (token[0] === "<") {
        const inside = token.slice(1, -1);
        const user = inside.match(/^@([UW][A-Z0-9]{8,20})(?:\|[^<>\n]*)?$/);
        const channel = inside.match(/^#([CG][A-Z0-9]{8,20})(?:\|([^<>\n]+))?$/);
        if (user) {
          const name = context.users?.get(user[1]);
          node = doc.createElement("span"); node.className = name ? "message-mention" : "message-mention is-unresolved";
          node.title = name ? `Slack user ID: ${user[1]}` : `表示名未取得 · Slack user ID: ${user[1]}`;
          node.textContent = `@${name || "名前未取得"}`;
        } else if (channel) {
          node = doc.createElement("span"); node.className = "message-channel-reference";
          node.title = `Slack channel ID: ${channel[1]}`;
          node.textContent = `#${context.channels?.get(channel[1]) || decodeText(channel[2] || "チャンネル名未取得")}`;
        } else if (/^!(?:here|channel|everyone)$/.test(inside)) {
          node = doc.createElement("span"); node.className = "message-mention"; node.textContent = `@${inside.slice(1)}`;
        } else if (inside.startsWith("!date^") && inside.includes("|")) {
          node = doc.createTextNode(decodeText(inside.slice(inside.indexOf("|") + 1)));
        } else if (/^!subteam\^[A-Z0-9]+(?:\|[^<>\n]+)?$/.test(inside)) {
          node = doc.createElement("span"); node.className = "message-mention";
          node.textContent = decodeText(inside.includes("|") ? inside.slice(inside.indexOf("|") + 1) : "@グループ名未取得");
        } else {
          const split = inside.indexOf("|");
          const address = decodeText(split === -1 ? inside : inside.slice(0, split));
          try {
            const url = new URL(address);
            if (["http:", "https:", "mailto:"].includes(url.protocol) && !url.username && !url.password) {
              node = doc.createElement("span"); node.className = "message-link";
              node.title = `${address}（リンク先への移動は未対応）`;
              node.textContent = split === -1 ? address : decodeText(inside.slice(split + 1));
            }
          } catch { /* Unrecognized syntax remains literal text. */ }
        }
      } else if (depth < 2 && ["*", "_", "~"].includes(token[0])) {
        const before = text[match.index - 1] || "";
        const after = text[match.index + token.length] || "";
        if (token[0] !== "_" || (!/[\p{L}\p{N}]/u.test(before) && !/[\p{L}\p{N}]/u.test(after))) {
          node = doc.createElement({ "*": "strong", "_": "em", "~": "s" }[token[0]]);
          inline(doc, node, token.slice(1, -1), context, depth + 1);
        }
      }
      // Unrecognized syntax stays in the pending text, so that a custom emoji
      // name that it overlaps is still found.
      if (!node) continue;
      literal(text.slice(offset, match.index)); target.append(node);
      offset = match.index + token.length;
    }
    literal(text.slice(offset));
  }
  function render(doc, value, context = {}) {
    const text = typeof value === "string" ? value : "";
    const fragment = doc.createDocumentFragment();
    let quote = null, remainingQuote = false, code = null, codeLines = 0;
    for (const line of text.replace(/\r\n?/g, "\n").split("\n")) {
      if (code) {
        if (/^\s*```\s*$/.test(line)) { code = null; continue; }
        code.textContent += (codeLines++ ? "\n" : "") + decodeText(line); continue;
      }
      if (/^\s*```(?:[a-zA-Z0-9_-]+)?\s*$/.test(line)) {
        const pre = doc.createElement("pre"); pre.className = "message-code-block";
        code = doc.createElement("code"); codeLines = 0; pre.append(code); fragment.append(pre); quote = null; continue;
      }
      const quoted = line.match(/^(?:>|&gt;){1,3}[ \t]?(.*)$/);
      if (quoted && /^(?:>>>|&gt;&gt;&gt;)/.test(line)) remainingQuote = true;
      if (quoted || remainingQuote) {
        if (!quote) { quote = doc.createElement("blockquote"); quote.className = "message-quote"; fragment.append(quote); }
        else quote.append(doc.createElement("br"));
        inline(doc, quote, quoted ? quoted[1] : line, context);
      } else {
        quote = null;
        const paragraph = doc.createElement("div"); paragraph.className = line ? "message-paragraph" : "message-blank";
        if (line) inline(doc, paragraph, line, context); else paragraph.setAttribute("aria-hidden", "true");
        fragment.append(paragraph);
      }
    }
    return fragment;
  }
  return Object.freeze({ render, decodeText, emojiNode });
});
