set client_min_messages = warning;
drop schema if exists cmp cascade; create schema cmp; set search_path = cmp;
create table customers (id bigint primary key, name text collate "C" not null, city text collate "C", joined date not null);
create table orders (id bigint primary key, customer bigint not null, day date not null, at timestamp not null, status text collate "C" not null, total float8 not null, discount float8, items bigint not null);
create table stock (warehouse bigint, item bigint, qty bigint, price numeric not null, primary key (warehouse, item));
