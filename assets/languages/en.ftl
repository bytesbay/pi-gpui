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
