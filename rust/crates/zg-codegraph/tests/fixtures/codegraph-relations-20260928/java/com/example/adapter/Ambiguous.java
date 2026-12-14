package com.example.adapter;

import com.example.adapter.core.Helper;
import static com.example.adapter.core.Helper.make;

public class Ambiguous {
    private final First first = new First();
    private final Second second = new Second();

    public String ambiguousCall() {
        return first.fetch();
    }

    public String negativeCall() {
        return missing();
    }

    public int importedUser(Helper helper) {
        return helper.make(1);
    }
}
