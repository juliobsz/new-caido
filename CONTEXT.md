# Project identity

**Working name and repository slug:** `new-caido`. Julio chose this as a placeholder. The permanent product name is undecided. The project is a desktop-first HTTP inspection workbench.

Keep this file as the source of truth for the working name. Use descriptive module and crate names such as `workbench-core`. Choose stable project and data identifiers independently of branding so a rename does not require users to migrate saved projects. Automation should identify the GitHub repository and T3 project by their IDs and read the current remote URL from Git.

When Julio chooses the permanent name, update this file, rename the GitHub repository, update the local `origin` URL, and check the T3 display name and Grok binding. Search the tree for the old slug to find any packaging or user-facing references introduced since initialization.
