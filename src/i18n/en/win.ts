import type zh from "../zh/win";
import type { Strings } from "../types";

export default {
  menu: "Menu (Alt)",
  troubleTitle: "The saved passwords can’t be opened",
  /** 关于 DBCubby (1.17.0). */
  aboutVersion: "Version {version}",
  aboutBuild: "Build {build}",
  retry: "Try Again",
  startOver: "Start Over…",
  startOverTitle: "Give up the saved passwords and start over?",
  startOverMessage: "You’ll have to enter the passwords of all connections and the AI keys again. The backup key is in this file too, so earlier encrypted backups won’t open after starting over (the backup files themselves aren’t deleted).",
  startOverDetail: "The password file that can’t be opened is renamed and stays in its folder, so it still works if the master key comes back. If Credential Manager is only unavailable for now, restart the PC and try again first.",
  startOverConfirm: "Start Over",
  folderTitle: "Other accounts could change the app’s data",
  /** After a banner title, before its text (1.17.0). */
  folderTitleEnd: ". ",
  folderClosed: "Other accounts could change the folder {folder}; now only you can use it. Check the addresses of your connections and your scheduled tasks. Until then, scheduled tasks, automatic snapshots and AI agent access are on hold.",
  folderLinks: "It also contains links to other places. What they lead to wasn’t checked: {links}",
  folderUnlinked: "A link in the place for the web view’s files was removed: {links}. The folder after the arrow wasn’t touched, and all its files are still there. Small settings kept in the app’s window go back to their defaults.",
  folderLinksTitle: "The data folder has links to other places",
  folderUnused: "These folders point somewhere else: {links}. DBCubby doesn’t read or write settings or backups through them (nor the AI agent’s settings and records). To have backups, quit DBCubby first, then make them ordinary folders again.",
  folderLinkedFiles: "These files point somewhere else (after each arrow is the file it points to): {files}. DBCubby reads and writes the files they point to as usual; make sure only you can change them there. To check: in File Explorer, find the file after the arrow, right-click it and choose Properties, then open the Security tab. Click each name in the list at the top and look at the “Modify” row below: only you, SYSTEM and Administrators should have it ticked. If there are others, such as Users or Everyone, or you’re not sure, quit DBCubby, copy the file after the arrow over, and replace the link before the arrow with it.",
  folderHeld: "Until you’ve checked, scheduled tasks, automatic snapshots and AI agent access are on hold.",
  folderConfirm: "I’ve Checked",
  folderOpenTitle: "Other accounts can change the app’s data",
  folderOpen: "The folder is {folder}. Scheduled tasks, automatic snapshots and AI agent access are off for this session.",
  startedOver: "Started over. The old password file is kept at: {path}",
} satisfies Strings<typeof zh>;
