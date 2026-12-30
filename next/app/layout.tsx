import type { Metadata } from "next";
import "@tick/ui/styles.css";
import "./site.css";
export const metadata: Metadata = {
  openGraph: {
    type: "website",
    siteName: "Task-tick",
    images: [{
      url: "https://task-tick-beige.vercel.app/share.png",
      width: 1200,
      height: 630,
      alt: "Task-tick · Todos, watchlists and widgets",
    }],
  },
  twitter: { card: "summary_large_image" },
  title: {
    default: "Task-tick — A little less on your mind",
    template: "%s · Task-tick",
  },
  description:
    "Todos, a watchlist, and widgets that keep your day within reach. Android, Linux, and web. Offline first.",
};
export default function Layout({ children }: { children: React.ReactNode }) {
  return (
    <html lang="en" suppressHydrationWarning>
      <body>{children}</body>
    </html>
  );
}
