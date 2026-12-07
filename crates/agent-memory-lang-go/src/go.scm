(function_declaration name: (_) @name) @symbol.function
(method_declaration name: (_) @name) @symbol.method
(type_spec name: (_) @name) @symbol.type
(method_elem name: (_) @name) @symbol.method
(package_clause (package_identifier) @name) @symbol.package
(import_spec path: (_) @target) @link.imports
(comment) @doc
(if_statement) @span.guard
(expression_case) @span.match-arm
(type_case) @span.match-arm
(return_statement) @span.return
