import { redirect } from "next/navigation";

export default async function AutoComboRedirectPage() {
  redirect("/dashboard/combos?filter=intelligent");
}
