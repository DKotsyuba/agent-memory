(function_definition name: (_) @name) @symbol.function
(class_definition name: (_) @name) @symbol.class
(function_definition body: (block . (expression_statement (string) @doc))) @owner
(class_definition body: (block . (expression_statement (string) @doc))) @owner
(module . (expression_statement (string) @doc))
(call function: (_) @target) @link.calls
(import_statement name: [(dotted_name) (aliased_import name: (dotted_name))] @target) @link.imports
(import_from_statement module_name: (_) @target) @link.imports
(if_statement) @span.guard
(case_clause) @span.match-arm
(return_statement) @span.return
(raise_statement) @span.error
