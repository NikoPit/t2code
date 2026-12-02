# Choosing a model

The threads menu footer shows the harness, model, and reasoning level for new threads. Press `m` to change them. Type in the popup to search the model names, identifiers, descriptions, or harness name. Use the arrow keys and Enter to choose a model, then choose one of its supported reasoning levels. Models without a reasoning choice apply immediately.

Press Escape to return from reasoning selection to the model list. Press Escape again to cancel. The selection changes only after you confirm the final choice.

Press `n` to open a draft with the selected settings. The draft keeps its settings if you change the defaults later. The harness creates a saved thread when you send its first non-empty message. Empty drafts stay out of the saved thread list.

Inside a conversation, submit `/model` to change that thread's model and reasoning level. The popup lists models from that thread's harness. It applies the choice to the next turn, including when a turn is already running. Follow-ups sent to the running turn keep that turn's model. The change does not affect the defaults for new threads.

This version supports Codex. It loads models and supported reasoning levels from Codex and starts with the Codex settings for the project directory. Selections apply within the current t2code session. A saved thread retains the model settings accepted by its harness.
