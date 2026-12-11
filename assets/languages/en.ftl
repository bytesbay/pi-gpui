# Pi GPUI in English. This is the source catalog: every other language is a
# file like this one with the same ids, and a text that a language does not
# have is shown from here.
#
# The format is Fluent (https://projectfluent.org/fluent/guide/).
#   id = Text with a { $name } that the app fills in.
# A text that depends on a number picks a form by it:
#   sessions = { $count ->
#       [one] { $count } session
#      *[other] { $count } sessions
#   }
# Keep the ids, the { $names } and the order of the lines as they are.

# The name of this language, in the language itself.
language-name = English

## The window without an open session

hub-add-a-project-folder-to-get = Add a project folder to get started
hub-pick-a-session-on-the-left = Pick a session on the left or start a new one
hub-add-project = Add project
hub-new-session = New session

## Closing a session that is still working

hub-close-session = Close "{ $title }"?
hub-pi-is-still-working-in-this = pi is still working in this session. Closing it stops the run. The session itself is kept.
hub-close = Close
hub-cancel = Cancel

## Chat: the command menu, the session tree and the context ring

chat-select = Select
chat-complete = Complete
chat-run = Run
chat-add-the-skill = Add the skill
chat-close = Close
chat-loading-the-session-tree = Loading the session tree…
chat-tree-empty = Nothing here yet: send a message first.
chat-your-message = Your message
chat-answer = Answer
chat-compaction-summary = Compaction summary
chat-branch-summary = Branch summary
chat-session-tree = Session tree
# Under the title: "12 entries, 2 branch points".
chat-tree-summary = { $entries ->
    [one] { $entries } entry
   *[other] { $entries } entries
}, { $branches ->
    [0] no branches
    [one] { $branches } branch point
   *[other] { $branches } branch points
}
chat-move = Move
chat-branches = Branches
chat-go-here = Go here
chat-go-here-summarize = Go here, summarize the branch you leave
chat-fork-into-a-new-session = Fork into a new session
chat-context-compacted = Context compacted
chat-branch-summary-of = Branch summary: { $text }
# Who wrote an entry of the tree.
chat-tree-you = You
# A mark on the entry of the tree the session is at.
chat-tree-current = current
chat-context-used = Context { $percent }% used
chat-context-usage = Context usage
chat-context-used-of = { $percent }% used · { $tokens } / { $window } tokens
chat-context-known-later = Known after the next answer · { $window } tokens
chat-unknown-for-this-model = Unknown for this model
chat-compacts-automatically-at = Compacts automatically at { $percent }%
chat-automatic-compaction-is-off = Automatic compaction is off
chat-context-window = Context window
chat-last-turn = Last turn
chat-cache-share = { $percent }% cached
chat-expires-in = Expires in
# Instead of the time left, in "Expires in".
chat-cache-expired = expired
chat-prompt-cache = Prompt cache
chat-plan-limits = Plan limits
# { $time } is a duration: "2h 10m".
chat-resets-in = resets in { $time }
# { $limit } is the name of a plan limit: "5 hours", "week".
chat-limit-used = { $percent }% of { $limit }
chat-last-answer = Last answer
chat-speed = Speed
chat-written = Written
chat-this-session = This session
chat-input-output = Input / Output
chat-cache-read-write = Cache read / write
chat-cost = Cost
chat-subscription = Subscription
