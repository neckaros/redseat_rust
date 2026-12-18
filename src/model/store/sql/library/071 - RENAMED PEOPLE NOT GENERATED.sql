-- A person made from a group of faces is generated until named, and a rename did not
-- say so: the people renamed since are named, no longer generated.
UPDATE people SET generated = 0
    WHERE generated = 1 AND substr(ifnull(name, ''), 1, 15) <> 'Unknown Person ';
